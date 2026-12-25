//! One org: the real `preci-server`, its policy repo and its app repos.
//!
//! Stubs stand in for GitHub, the identity provider and `gh`. Everything else is the built
//! programs, talking over real HTTP. The remotes are bare repos on this computer behind their
//! github.com addresses (`insteadOf`).

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Output, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use preci_attest::dsse::Envelope;
use preci_attest::keys::SecretKey;
use preci_client::Client;
use preci_core::repo_name::RepoName;
use preci_server::clock::SystemClock;
use preci_server::savings::{self, Savings};
use preci_server::settings::Urls;
use preci_server::store::open_sqlite;
use preci_server::{App, vals};
use preci_stubs::{StubCheckRun, StubGithub, StubOidc, gh_path};
use preci_testkit::{built_server, sandboxed};
use serde_json::{Value, json};

use crate::machine::Machine;
use preci_testkit::install_program;

/// The setup link of a server that runs already. Without it the test starts its own.
const SERVER: &str = "PRECI_E2E_SERVER";
/// Where that server was told to find GitHub, such as `127.0.0.1:8790`. The stub listens there.
const GITHUB: &str = "PRECI_E2E_GITHUB";

pub const ADMIN: &str = "admin@acme.test";
pub const POLICY: &str = "acme/policy";
/// The required check, as `preci-server` names it.
pub const VERIFIED: &str = "preci/verified";

/// Only stops a hung test; nothing is measured against it.
const HANG: Duration = Duration::from_secs(120);

pub fn text(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

/// Asks again until there is an answer.
#[track_caller]
pub fn until<T>(what: &str, mut look: impl FnMut() -> Option<T>) -> T {
    let started = Instant::now();
    loop {
        if let Some(found) = look() {
            return found;
        }
        assert!(started.elapsed() < HANG, "never happened: {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

// ---- HTTP ---------------------------------------------------------------------------------------

#[derive(Debug)]
pub struct Answer {
    pub status: u16,
    /// The content type.
    pub kind: String,
    pub location: String,
    pub body: String,
    /// As a `Cookie` header.
    cookies: String,
}

impl Answer {
    #[track_caller]
    pub fn json(&self) -> Value {
        assert_eq!(self.kind, "application/json", "{self:?}");
        serde_json::from_str(&self.body).unwrap_or_else(|e| panic!("{e}: {self:?}"))
    }

    /// The code of an error answer.
    #[track_caller]
    pub fn refused(&self, status: u16) -> String {
        assert_eq!(self.status, status, "{self:?}");
        self.json()["error"].as_str().unwrap_or_default().into()
    }

    #[track_caller]
    pub fn is(self, status: u16) -> Answer {
        assert_eq!(self.status, status, "{self:?}");
        self
    }
}

/// One request, without following redirects.
pub fn call(method: &str, url: &str, headers: &[(&str, &str)], body: String) -> Answer {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .max_redirects(0)
        .max_redirects_will_error(false)
        .http_status_as_error(false)
        .proxy(None)
        .build()
        .into();
    let mut request = ureq::http::Request::builder().method(method).uri(url);
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let mut response = agent
        .run(request.body(body).expect("a request"))
        .unwrap_or_else(|e| panic!("{method} {url}: {e}"));
    let header = |name: &str| {
        let value = response.headers().get(name);
        value.map_or_else(String::new, |v| v.to_str().expect("ASCII").to_string())
    };
    let (kind, location) = (header("content-type"), header("location"));
    let cookies: Vec<String> = response
        .headers()
        .get_all("set-cookie")
        .iter()
        .filter_map(|line| Some(line.to_str().ok()?.split(';').next()?.to_string()))
        .collect();
    Answer {
        status: response.status().as_u16(),
        kind,
        location,
        body: response.body_mut().read_to_string().expect("a text body"),
        cookies: cookies.join("; "),
    }
}

fn form(fields: &[(&str, &str)]) -> String {
    let encoded = |text: &str| -> String { text.bytes().map(|b| format!("%{b:02X}")).collect() };
    let pairs: Vec<String> = fields
        .iter()
        .map(|(name, value)| format!("{name}={}", encoded(value)))
        .collect();
    pairs.join("&")
}

const FORM: (&str, &str) = ("content-type", "application/x-www-form-urlencoded");
const JSON: (&str, &str) = ("content-type", "application/json");

// ---- the server ---------------------------------------------------------------------------------

pub struct Server {
    /// `None` for a server that somebody else started.
    child: Option<Child>,
    pub url: String,
    setup_token: String,
    /// Its database, its log and the seconds its clock is ahead.
    pub dir: tempfile::TempDir,
}

impl Server {
    /// Starts the server and reads the setup link, as a person does from the log.
    fn start(github_api: &str) -> Server {
        let dir = tempfile::tempdir().expect("temp dir");
        let log = fs::File::create(dir.path().join("log.txt")).expect("the server's log");
        let mut command = sandboxed(built_server());
        for name in [
            "PRECI_DATABASE_URL",
            "PRECI_PUBLIC_URL",
            "PRECI_GITHUB_URL",
            "RUST_LOG",
        ] {
            command.env_remove(name);
        }
        let mut child = command
            .args(["--listen", "127.0.0.1:0", "--data"])
            .arg(dir.path().join("data"))
            .env("PRECI_GITHUB_API_URL", github_api)
            .env("PRECI_TEST_CLOCK_FILE", dir.path().join("ahead"))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(log)
            .spawn()
            .expect("start preci-server");
        let mut line = String::new();
        BufReader::new(child.stdout.take().expect("stdout"))
            .read_line(&mut line)
            .expect("the setup line");
        let link = line
            .strip_prefix("Open ")
            .and_then(|rest| rest.strip_suffix(" to finish setup\n"))
            .unwrap_or_else(|| panic!("no setup link in {line:?}"));
        Server::at(link, Some(child), dir)
    }

    fn at(link: &str, child: Option<Child>, dir: tempfile::TempDir) -> Server {
        let (url, token) = link.split_once("/setup?token=").expect("a setup link");
        Server {
            child,
            url: url.into(),
            setup_token: token.into(),
            dir,
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let Some(child) = &mut self.child else { return };
        let _ = child.kill();
        let _ = child.wait();
        if std::thread::panicking() {
            let log = fs::read_to_string(self.dir.path().join("log.txt")).unwrap_or_default();
            let lines: Vec<&str> = log.lines().collect();
            let last = &lines[lines.len().saturating_sub(60)..];
            eprintln!("--- the server's log ---\n{}", last.join("\n"));
        }
    }
}

// ---- the org ------------------------------------------------------------------------------------

/// A working copy, and the bare repo that stands for the one on GitHub.
pub struct Repo {
    pub slug: &'static str,
    pub dir: PathBuf,
    pub bare: PathBuf,
}

impl Repo {
    pub fn write(&self, path: &str, contents: &str) {
        let path = self.dir.join(path);
        fs::create_dir_all(path.parent().expect("a folder")).expect("create folders");
        fs::write(path, contents).expect("write a file");
    }

    pub fn read(&self, path: &str) -> String {
        fs::read_to_string(self.dir.join(path)).unwrap_or_else(|e| panic!("{path}: {e}"))
    }

    /// Replaces text that must be there exactly once.
    #[track_caller]
    pub fn edit(&self, path: &str, from: &str, to: &str) {
        let text = self.read(path);
        assert_eq!(text.matches(from).count(), 1, "{from:?} in {path}:\n{text}");
        self.write(path, &text.replace(from, to));
    }
}

/// The newest signed result of a repo, as the server keeps it.
#[derive(Debug)]
pub struct NewestResult {
    pub sha: String,
    pub agent: Option<String>,
    pub compliance: String,
    pub decision: Option<String>,
}

pub struct Org {
    pub machine: Machine,
    pub gh: StubGithub,
    idp: StubOidc,
    pub server: Server,
    /// The admin's web session.
    admin: String,
    signer: SecretKey,
    /// How often the policy repo's release workflow has started.
    releases: AtomicU64,
}

impl Org {
    /// A computer with preci and `gh`, and a server that nobody has set up yet.
    pub fn new(machine: Machine) -> Org {
        let given = std::env::var(SERVER).ok();
        let gh = match (&given, std::env::var(GITHUB)) {
            (None, _) => StubGithub::start(),
            (Some(_), Ok(address)) => StubGithub::start_at(&address),
            (Some(_), Err(_)) => panic!("{SERVER} is set, so {GITHUB} has to be set too"),
        };
        let server = match &given {
            None => Server::start(&gh.url()),
            Some(link) => Server::at(link, None, tempfile::tempdir().expect("temp dir")),
        };
        let mut org = Org {
            machine,
            gh,
            idp: StubOidc::start(),
            server,
            admin: String::new(),
            signer: SecretKey::generate(),
            releases: AtomicU64::new(0),
        };
        let bin = org.root().join("bin");
        let gh_name = format!("gh{}", std::env::consts::EXE_SUFFIX);
        install_program(gh_path(), bin.join(gh_name));
        let url = org.gh.url();
        org.machine
            .env
            .push(("PRECI_STUB_GITHUB", url.clone().into()));
        // npm must not ask its registry about updates or audits.
        // How often a background sender looks whether the push has arrived.
        org.machine.env.push(("PRECI_TEST_POLL_MS", "200".into()));
        for name in [
            "npm_config_audit",
            "npm_config_fund",
            "npm_config_update_notifier",
        ] {
            org.machine.env.push((name, "false".into()));
        }
        org.git_config("user.name", "Dev A");
        org.git_config("user.email", "dev-a@acme.test");
        org
    }

    /// Whether the test can move the clock: only a debug build has the hook.
    pub fn can_move_time(&self) -> bool {
        self.server.child.is_some()
    }

    /// Moves the clocks of the server and of GitHub forward.
    pub fn advance(&self, seconds: i64) {
        assert!(self.can_move_time());
        let file = self.server.dir.path().join("ahead");
        let before = fs::read_to_string(&file).map_or(0, |t| t.parse::<i64>().expect("seconds"));
        let new = file.with_extension("new");
        fs::write(&new, (before + seconds).to_string()).expect("write the clock");
        self.gh.advance(seconds);
        fs::rename(new, file).expect("move the clock");
    }

    fn root(&self) -> &Path {
        self.machine.root.path()
    }

    fn git_config(&self, name: &str, value: &str) {
        self.machine
            .git_ok(self.root(), &["config", "--global", name, value]);
    }

    // ---- setup ----

    /// A request from the setup page. Its browser also sends the admin's session, once there is one.
    fn setup(&self, method: &str, path: &str, body: Option<Value>) -> Answer {
        let session = [
            ("cookie", self.admin.as_str()),
            ("origin", self.server.url.as_str()),
        ];
        let signed_in = !self.admin.is_empty();
        self.with_link(method, path, body, if signed_in { &session } else { &[] })
    }

    /// The same from somebody who only has the setup link, such as from the server's log.
    pub fn with_link_alone(&self, method: &str, path: &str, body: Option<Value>) -> Answer {
        self.with_link(method, path, body, &[])
    }

    fn with_link(
        &self,
        method: &str,
        path: &str,
        body: Option<Value>,
        session: &[(&str, &str)],
    ) -> Answer {
        let token = format!("Bearer {}", self.server.setup_token);
        let url = format!("{}/api/v1/{path}", self.server.url);
        let body = body.map_or_else(String::new, |b| b.to_string());
        let mut headers = vec![("authorization", token.as_str()), JSON];
        headers.extend(session);
        call(method, &url, &headers, body)
    }

    pub fn setup_status(&self) -> Value {
        self.setup("GET", "setup/status", None).is(200).json()
    }

    pub fn setup_link(&self) -> String {
        format!(
            "{}/setup?token={}",
            self.server.url, self.server.setup_token
        )
    }

    /// The first page of the wizard: the sign-in provider, then the admin's first sign-in.
    pub fn save_provider_and_sign_in(&mut self) {
        let provider = json!({
            "issuer": self.idp.issuer(),
            "client_id": self.idp.client_id(),
            "client_secret": self.idp.client_secret(),
            "admin_email": ADMIN,
        });
        self.setup("POST", "setup/oidc", Some(provider)).is(204);
        self.admin = self.sign_in(ADMIN);
    }

    /// Signs in as a browser would. Returns the session cookie.
    fn sign_in(&self, email: &str) -> String {
        self.idp.sign_in_as(email);
        let start = call(
            "GET",
            &format!("{}/auth/login", self.server.url),
            &[],
            String::new(),
        );
        let start = start.is(303);
        let back = call("GET", &start.location, &[], String::new());
        assert!(back.location.starts_with(&self.server.url), "{back:?}");
        let cookie = [("cookie", start.cookies.as_str())];
        let done = call("GET", &back.location, &cookie, String::new()).is(303);
        done.cookies
    }

    /// The second page: the browser posts the manifest to GitHub, which sends it back with a code.
    pub fn register_app(&self) {
        let app = self
            .setup("GET", "setup/github-app?org=acme", None)
            .is(200)
            .json();
        // The person's browser would go to github.com, which is the stub here.
        let page = app["register_url"].as_str().expect("register_url");
        let page = page
            .strip_prefix("https://github.com")
            .unwrap_or_else(|| panic!("{page}"));
        let state = app["state"].as_str().expect("state");
        let url = format!("{}{page}?state={state}", self.gh.url());
        let body = form(&[("manifest", &app["manifest"].to_string())]);
        let made = call("POST", &url, &[FORM, ("user-agent", "browser")], body);
        assert!(
            made.location.starts_with(&self.server.url),
            "GitHub sends the browser back to the server: {made:?}"
        );
        let done = call("GET", &made.location, &[], String::new()).is(303);
        assert_eq!(done.location, format!("{}/setup", self.server.url));
    }

    /// The third page: the public half of the key that signs the policy.
    pub fn add_bundle_key(&self) {
        let key = json!({"public_key": self.signer.public().to_string()});
        self.setup("POST", "bundle-keys", Some(key)).is(204);
    }

    pub fn finish_setup(&self) -> Answer {
        self.setup("POST", "setup/finish", None)
    }

    // ---- the server's pages, and its own machine ----

    /// The page after sign-in, for the admin.
    #[track_caller]
    pub fn home(&self) -> String {
        let url = format!("{}/", self.server.url);
        call("GET", &url, &[("cookie", &self.admin)], String::new())
            .is(200)
            .body
    }

    /// Whether the server's machine is this one, so that its database can be opened here.
    pub fn has_own_server(&self) -> bool {
        self.server.child.is_some()
    }

    /// `preci-server admin …`, beside the running server.
    #[track_caller]
    pub fn server_admin(&self, args: &[&str]) -> String {
        let dir = self.server.dir.path();
        let out = sandboxed(built_server())
            .env_remove("PRECI_DATABASE_URL")
            .env("PRECI_DATA", dir.join("data"))
            .env("PRECI_PUBLIC_URL", &self.server.url)
            .env("PRECI_TEST_CLOCK_FILE", dir.join("ahead"))
            .arg("admin")
            .args(args)
            .stdin(Stdio::null())
            .output()
            .expect("start preci-server");
        assert!(out.status.success(), "{args:?}: {out:?}");
        String::from_utf8(out.stdout).expect("UTF-8")
    }

    /// The server's state, read beside it. Nothing shows the savings or the results yet.
    fn beside(&self) -> App {
        let database = self.server.dir.path().join("data").join("preci.db");
        let store = open_sqlite(&database).expect("the server's database");
        let urls = Urls::new(&self.server.url).expect("the server's address");
        App::beside(store, Arc::new(SystemClock), urls)
    }

    pub fn savings(&self) -> Savings {
        savings::summary(&self.beside(), None, 0).expect("the savings")
    }

    pub fn newest_result(&self, repo: &Repo) -> NewestResult {
        let app = self.beside();
        let name = RepoName::parse(repo.slug).expect("a repo name").to_string();
        let rows = app
            .store
            .query(
                "SELECT a.sha, a.agent, a.compliance, heads.decision FROM attestations a \
                 LEFT JOIN heads ON heads.repo = a.repo AND heads.sha = a.sha \
                 WHERE a.repo = $1 ORDER BY a.id DESC LIMIT 1",
                &vals![name],
            )
            .expect("the results");
        let row = rows.first().expect("a result");
        let text = |column: &str| row.opt_text(column).expect(column).map(String::from);
        NewestResult {
            sha: text("sha").expect("a commit"),
            agent: text("agent"),
            compliance: text("compliance").expect("a label"),
            decision: text("decision"),
        }
    }

    /// Opens a page and every file it names. Returns the page's HTML.
    #[track_caller]
    pub fn open_page(&self, url: &str) -> String {
        let page = call("GET", url, &[("cookie", &self.admin)], String::new()).is(200);
        assert_eq!(page.kind, "text/html; charset=utf-8", "{url}");
        let mut files = 0;
        for part in page.body.split(['"', '\'']) {
            let kind = match part.rsplit_once('.') {
                Some((_, "js")) => "text/javascript; charset=utf-8",
                Some((_, "css")) => "text/css; charset=utf-8",
                _ => continue,
            };
            // Both pages are at the root of the server, and so are relative addresses.
            let file = call(
                "GET",
                &format!("{}/{part}", self.server.url),
                &[],
                String::new(),
            );
            let file = file.is(200);
            assert_eq!(file.kind, kind, "{part}");
            assert!(file.body.len() > 500, "{part}: {} bytes", file.body.len());
            files += 1;
        }
        assert_eq!(files, 2, "a script and a style sheet:\n{}", page.body);
        page.body
    }

    // ---- this computer ----

    pub fn preci(&self, dir: &Path, args: &[&str]) -> Output {
        self.preci_with(dir, args, &[])
    }

    pub fn preci_with(&self, dir: &Path, args: &[&str], env: &[(&str, &str)]) -> Output {
        self.machine
            .command(&self.machine.preci)
            .args(args)
            .envs(env.iter().copied())
            .current_dir(dir)
            .stdin(Stdio::null())
            .output()
            .expect("run preci")
    }

    /// A preci command that must end with `code`. Returns what it said.
    #[track_caller]
    pub fn says(&self, dir: &Path, code: i32, args: &[&str]) -> String {
        let out = self.preci(dir, args);
        assert_eq!(
            out.status.code(),
            Some(code),
            "preci {args:?}: {}",
            text(&out)
        );
        text(&out)
    }

    /// `preci login <server>`, and the admin who types the code on another device.
    pub fn log_in(&self) {
        let mut child = self
            .machine
            .command(&self.machine.preci)
            .args(["login", &self.server.url])
            .current_dir(self.root())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("start preci login");
        let mut stdout = BufReader::new(child.stdout.take().expect("stdout"));
        let mut said = String::new();
        let code = loop {
            let mut line = String::new();
            let read = stdout.read_line(&mut line).expect("read the login");
            assert!(read > 0, "the login ended without a code: {said}");
            said.push_str(&line);
            if let Some((_, code)) = line.split_once("type this code: ") {
                break code.trim().to_string();
            }
        };
        let fingerprint = said
            .lines()
            .find_map(|line| line.strip_prefix("This computer's key: "))
            .and_then(|rest| rest.split_once(". "))
            .unwrap_or_else(|| panic!("no fingerprint: {said}"))
            .0;

        let url = format!("{}/login/device", self.server.url);
        let headers = [
            ("cookie", self.admin.as_str()),
            ("origin", self.server.url.as_str()),
            FORM,
        ];
        let page = call("POST", &url, &headers, form(&[("user_code", &code)])).is(200);
        assert!(
            page.body.contains(fingerprint),
            "the person can't compare the key {fingerprint}: {}",
            page.body
        );
        let agree = form(&[("user_code", &code), ("decision", "approve")]);
        call("POST", &url, &headers, agree).is(200);

        stdout.read_to_string(&mut said).expect("read the login");
        let done = child.wait_with_output().expect("the login ends");
        assert!(done.status.success(), "{said}{}", text(&done));
        assert!(said.contains("This computer is logged in until"), "{said}");
    }

    /// The person reads the commands that came with the policy and types the code.
    #[track_caller]
    pub fn approve_commands(&self, repo: &Repo) -> String {
        let waiting = self.says(&repo.dir, 2, &["run"]);
        // All of the commands wait, or only some of them.
        let told = [
            "nothing ran, because a person has not approved these commands",
            "not run, a person has to approve it first",
        ];
        assert!(told.iter().any(|t| waiting.contains(t)), "{waiting}");
        let out = self.preci_with(
            &repo.dir,
            &["approve", "policy"],
            &[("PRECI_TEST_APPROVE_CODE", "amber-fern")],
        );
        assert!(out.status.success(), "{}", text(&out));
        text(&out)
    }

    /// `preci run`, as JSON.
    #[track_caller]
    pub fn run_json(&self, repo: &Repo, code: i32) -> Value {
        let out = self.preci(&repo.dir, &["run", "--json"]);
        assert_eq!(out.status.code(), Some(code), "{}", text(&out));
        serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: {}", text(&out)))
    }

    /// The org part of `preci status`.
    #[track_caller]
    pub fn org_status(&self, repo: &Repo) -> Value {
        let out = self.preci(&repo.dir, &["status", "--json"]);
        assert!(out.status.success(), "{}", text(&out));
        let status: Value = serde_json::from_slice(&out.stdout).expect("JSON");
        status["org"].clone()
    }

    // ---- repos ----

    fn add_repo(&self, slug: &'static str) -> Repo {
        let name = slug.split_once('/').expect("owner/name").1;
        let repo = Repo {
            slug,
            dir: self.root().join("src").join(name),
            bare: self.root().join("github").join(format!("{name}.git")),
        };
        fs::create_dir_all(&repo.bare).expect("create folders");
        self.git(&repo.bare, &["init", "-q", "--bare", "-b", "main"]);
        let bare = repo.bare.to_string_lossy().replace('\\', "/");
        self.git_config(
            &format!("url.{bare}.insteadOf"),
            &format!("https://github.com/{slug}.git"),
        );
        self.gh.add_repo(slug, &repo.bare);
        repo
    }

    #[track_caller]
    pub fn git(&self, dir: &Path, args: &[&str]) -> String {
        self.machine.git_ok(dir, args)
    }

    pub fn head(&self, repo: &Repo) -> String {
        self.git(&repo.dir, &["rev-parse", "HEAD"])
    }

    #[track_caller]
    pub fn commit(&self, repo: &Repo, message: &str) -> String {
        self.git(&repo.dir, &["add", "-A"]);
        self.git(&repo.dir, &["commit", "-q", "-m", message]);
        self.head(repo)
    }

    /// The next commit holds the file as a program, on Windows too.
    pub fn make_executable(&self, repo: &Repo, path: &str) {
        #[cfg(unix)]
        {
            // The test runs it from this folder too.
            let text = repo.read(path);
            preci_testkit::write_program(repo.dir.join(path), text);
        }
        self.git(&repo.dir, &["add", "--chmod=+x", path]);
    }

    /// A plain `git push` of the current branch, which GitHub tells the server about.
    #[track_caller]
    pub fn push(&self, repo: &Repo) {
        self.git(&repo.dir, &["push", "-q", "-u", "origin", "HEAD"]);
        self.gh.sync(repo.slug);
    }

    /// A new branch from the newest `main`.
    pub fn branch(&self, repo: &Repo, name: &str) {
        self.git(&repo.dir, &["fetch", "-q", "origin"]);
        self.git(
            &repo.dir,
            &["checkout", "-q", "--no-track", "-b", name, "origin/main"],
        );
    }

    fn connect(&self, repo: &Repo) {
        let url = format!("https://github.com/{}.git", repo.slug);
        self.git(&repo.dir, &["remote", "add", "origin", &url]);
        self.push(repo);
        self.git(&repo.dir, &["remote", "set-head", "origin", "main"]);
    }

    /// `preci policy init`, and the push of what it wrote.
    pub fn new_policy_repo(&self) -> Repo {
        let repo = self.add_repo(POLICY);
        fs::create_dir_all(self.root().join("src")).expect("create folders");
        let dir = repo.dir.to_string_lossy().into_owned();
        let said = self.says(
            self.root(),
            0,
            &[
                "policy",
                "init",
                POLICY,
                "--server",
                &self.server.url,
                "--dir",
                &dir,
                "--no-create",
            ],
        );
        assert!(said.contains("gh repo create acme/policy"), "{said}");
        self.connect(&repo);
        repo
    }

    /// An app with one test and one hosted job. Its `.preci.yml` says which org it belongs to and
    /// lists the job, and nothing else.
    pub fn new_app(&self, slug: &'static str) -> Repo {
        let repo = self.add_repo(slug);
        fs::create_dir_all(&repo.dir).expect("create folders");
        self.git(&repo.dir, &["init", "-q", "-b", "main"]);
        let name = slug.split_once('/').expect("owner/name").1;
        let node = self.node_major();
        repo.write(
            "package.json",
            &format!(
                r#"{{
  "name": "{name}",
  "version": "1.0.0",
  "private": true,
  "scripts": {{
    "test": "node --test",
    "style": "node --check src/sum.js"
  }}
}}
"#
            ),
        );
        // No dependencies, so `npm ci` needs no network.
        repo.write(
            "package-lock.json",
            &format!(
                r#"{{
  "name": "{name}",
  "version": "1.0.0",
  "lockfileVersion": 3,
  "requires": true,
  "packages": {{ "": {{ "name": "{name}", "version": "1.0.0" }} }}
}}
"#
            ),
        );
        repo.write(".gitignore", "node_modules/\n");
        repo.write("src/sum.js", "exports.sum = (a, b) => a + b;\n");
        repo.write(
            "test/sum.test.js",
            r#"const test = require("node:test");
const assert = require("node:assert");
const { sum } = require("../src/sum.js");

test("adds two numbers", () => {
  assert.strictEqual(sum(2, 2), 4);
});
"#,
        );
        let runner = format!("{}-latest", RUNNER);
        // The workflow that the migration guide ends with, with one leg.
        let workflow = include_str!("../../../templates/migration/after.yml").replace("\r\n", "\n");
        let legs = r#""ubuntu-latest","windows-latest""#;
        assert!(workflow.contains(legs) && workflow.contains(r#"node-version: "22""#));
        repo.write(
            ".github/workflows/ci.yml",
            &workflow.replace(legs, &format!("\"{runner}\"")).replace(
                r#"node-version: "22""#,
                &format!("node-version: \"{node}\""),
            ),
        );
        repo.write(
            ".preci.yml",
            &format!(
                r#"version: 1
org:
  server: "{}"
  bundle_keys:
    - "{}"
hosted:
  - {{ id: ci.yml/test, leg: {runner}, name: "{}", os: {OS}, toolchain: {{ node: "{node}" }} }}
"#,
                self.server.url,
                self.signer.public(),
                job_name(),
            ),
        );
        self.commit(&repo, "An app");
        self.connect(&repo);
        repo
    }

    fn node_major(&self) -> String {
        let out = self.machine.command("node").arg("--version").output();
        let out = out.expect("node is required for the exit test: install Node 22");
        let version = String::from_utf8_lossy(&out.stdout);
        let major = version.trim().trim_start_matches('v').split('.').next();
        major.expect("a version").to_string()
    }

    // ---- pull requests ----

    /// The newest `preci/verified` of the server's App on a commit.
    pub fn verified(&self, repo: &Repo, sha: &str) -> Option<StubCheckRun> {
        let checks = self.gh.check_runs(repo.slug, sha);
        checks
            .into_iter()
            .rfind(|c| c.name == VERIFIED && c.app_id == self.gh.app_id())
    }

    /// Waits until `preci/verified` has this conclusion (`None` while it is in progress) and says
    /// `why`.
    #[track_caller]
    pub fn wait_verified(&self, repo: &Repo, sha: &str, conclusion: Option<&str>, why: &str) {
        let started = Instant::now();
        loop {
            let check = self.verified(repo, sha);
            if check.as_ref().is_some_and(|c| {
                c.conclusion.as_deref() == conclusion && plain(&c.summary).contains(why)
            }) {
                return;
            }
            assert!(
                started.elapsed() < HANG,
                "{} at {sha} should be {conclusion:?} with {why:?}, and is {check:#?}",
                repo.slug
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Makes the server judge a commit again, from facts newer than this call.
    #[track_caller]
    pub fn look_again(&self, repo: &Repo, sha: &str, pr: u64) {
        assert!(
            self.looks_again(repo, sha, pr, HANG),
            "never happened: the server judges {sha} of {} again",
            repo.slug
        );
    }

    /// Whether the server judges this commit again within `limit` for each of three events on `pr`.
    ///
    /// Each evaluation of a commit asks GitHub once which check it shows for that commit, after it
    /// has judged and before it posts. No sweep, no other commit and no cache does that. Evaluations
    /// of one commit never overlap. So the first question may come from one that began before this
    /// call, the second comes from one that began after it, and with the third that one has posted.
    pub fn looks_again(&self, repo: &Repo, sha: &str, pr: u64, limit: Duration) -> bool {
        let question = format!("/repos/{}/commits/{sha}/check-runs", repo.slug);
        let looks = || {
            let asked = self.gh.requests();
            asked.iter().filter(|r| r.path == question).count()
        };
        (0..3).all(|_| {
            let before = looks();
            let label = format!("look-{}", self.gh.requests().len());
            self.gh.label(repo.slug, pr, "dev-a", &label);
            let started = Instant::now();
            while looks() == before {
                if started.elapsed() > limit {
                    return false;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            true
        })
    }

    // ---- what somebody with the files of this computer can send ----

    /// The real client, with the login of this computer.
    pub fn client(&self) -> Client {
        let state = self.root().join("config/preci");
        Client::for_server_in(&state, &self.server.url).expect("the login of this computer")
    }

    /// The key that this computer signs results with.
    pub fn device_key(&self) -> SecretKey {
        let files = fs::read_dir(self.root().join("config/preci/devices")).expect("the logins");
        let keys: Vec<PathBuf> = files
            .map(|file| file.expect("a file").path())
            .filter(|path| path.extension().is_some_and(|e| e == "key"))
            .collect();
        assert_eq!(keys.len(), 1, "{keys:?}");
        SecretKey::load(&keys[0]).expect("a key")
    }

    /// `preci verify` of a commit that isn't pushed yet. Takes the signed result away before
    /// preci can send it.
    #[track_caller]
    pub fn unsent_result(&self, repo: &Repo) -> Envelope {
        let said = self.says(&repo.dir, 0, &["verify"]);
        assert!(said.contains("is not pushed yet"), "{said}");
        let file = format!(".git/preci/outbox/{}.json", self.head(repo));
        let saved: Value = serde_json::from_str(&repo.read(&file)).expect("JSON");
        fs::remove_file(repo.dir.join(file)).expect("take the result");
        serde_json::from_value(saved["envelope"].clone()).expect("an envelope")
    }

    /// `preci verify` of a pushed commit, whose result the server must take.
    #[track_caller]
    pub fn verify(&self, repo: &Repo, code: i32) -> String {
        let said = self.says(&repo.dir, code, &["verify"]);
        let sha = self.head(repo);
        let accepted = format!(
            "the org server accepted the result for {}: https://github.com/{}/commit/{sha}",
            &sha[..7],
            repo.slug
        );
        assert!(said.contains(&accepted), "{said}");
        said
    }

    // ---- the release workflow ----

    /// What a push to the policy repo's `main` starts: a new run of `release.yml`.
    #[track_caller]
    pub fn release(&self, policy: &Repo) -> u64 {
        let number = self.releases.load(Ordering::SeqCst) + 1;
        let commit = self.git(&policy.bare, &["rev-parse", "main"]);
        let out = self.release_run(policy, number, &commit);
        assert!(out.status.success(), "{}", text(&out));
        assert!(
            text(&out).contains(&format!("Released policy version {number} for acme")),
            "{}",
            text(&out)
        );
        // The stub of `gh` doesn't tell the rules. That is worth a warning and stops nothing.
        assert!(
            text(&out).contains("::warning title=preci policy::"),
            "{}",
            text(&out)
        );
        number
    }

    /// Runs `release.yml` of `commit` as run `number`. GitHub keeps the number and the commit when
    /// somebody runs an old one again.
    pub fn release_run(&self, policy: &Repo, number: u64, commit: &str) -> Output {
        self.releases.fetch_max(number, Ordering::SeqCst);
        self.workflow(policy, "release", number, commit)
    }

    /// Runs the commands of a workflow of the policy repo on a fresh checkout, and stops at the
    /// first that fails. The step that installs preci is left out: this computer has it.
    pub fn workflow(&self, policy: &Repo, name: &str, number: u64, commit: &str) -> Output {
        let checkout = tempfile::tempdir_in(self.root()).expect("temp dir");
        let url = format!("https://github.com/{}.git", policy.slug);
        let dir = checkout.path().join("policy");
        self.git(
            checkout.path(),
            &["clone", "-q", &url, &dir.to_string_lossy()],
        );
        self.git(&dir, &["checkout", "-q", "--detach", commit]);

        let file = dir.join(format!(".github/workflows/{name}.yml"));
        let yaml: Value =
            serde_norway::from_str(&fs::read_to_string(file).expect("the workflow")).expect("YAML");
        let trigger = &yaml["on"];
        match name {
            "release" => assert_eq!(trigger["push"]["branches"], json!(["main"])),
            _ => assert_eq!(trigger, "pull_request"),
        }
        let mut last = None;
        for step in yaml["jobs"][name]["steps"].as_array().expect("steps") {
            let Some(run) = step["run"].as_str() else {
                continue;
            };
            if step["name"] == "Install preci" {
                continue;
            }
            let mut bash = self.machine.command(bash());
            bash.args(["-e", "-c", run])
                .current_dir(&dir)
                .env("GITHUB_ACTIONS", "true")
                .env("GITHUB_RUN_NUMBER", number.to_string())
                .env("GITHUB_REPOSITORY", policy.slug)
                .stdin(Stdio::null());
            for env in [&yaml["env"], &step["env"]] {
                for (key, value) in env.as_object().into_iter().flatten() {
                    let value = value.as_str().expect("a text");
                    if value == "${{ secrets.PRECI_BUNDLE_KEY }}" {
                        assert_eq!(yaml["jobs"][name]["environment"], "release");
                        bash.env(key, self.signer.expose_text().as_str());
                    } else if value == "${{ github.token }}" {
                        bash.env(key, "stub-job-token");
                    } else {
                        assert!(!value.contains("${{"), "{key}: {value}");
                        bash.env(key, value);
                    }
                }
            }
            let out = bash.output().expect("run bash");
            let failed = !out.status.success();
            last = Some(out);
            if failed {
                break;
            }
        }
        last.expect("a step with a command")
    }
}

/// Texts are escaped for Markdown when they are posted.
pub fn plain(summary: &str) -> String {
    summary.replace('\\', "").replace("\n\n", "\n")
}

#[cfg(target_os = "linux")]
const PLATFORM: (&str, &str) = ("linux", "ubuntu");
#[cfg(target_os = "macos")]
const PLATFORM: (&str, &str) = ("macos", "macos");
#[cfg(target_os = "windows")]
const PLATFORM: (&str, &str) = ("windows", "windows");

/// This computer's OS in a `hosted` list, and the start of its runner's name.
pub const OS: &str = PLATFORM.0;
pub const RUNNER: &str = PLATFORM.1;

/// What GitHub charges for a minute of that runner, in millionths of a dollar.
pub const RATE: u64 = match OS.as_bytes()[0] {
    b'l' => 6_000,
    b'w' => 10_000,
    _ => 62_000,
};

/// The hosted job of the apps, as GitHub shows it.
pub fn job_name() -> String {
    format!("test ({RUNNER}-latest)")
}

/// On Windows the `bash` on PATH can be the one of WSL. Git has its own, as on GitHub's runners.
fn bash() -> PathBuf {
    if !cfg!(windows) {
        return "bash".into();
    }
    let out = sandboxed("git").arg("--exec-path").output();
    let core = String::from_utf8(out.expect("run git").stdout).expect("UTF-8");
    // `<Git>/mingw64/libexec/git-core`
    let git = Path::new(core.trim()).ancestors().nth(3);
    let bash = git.expect("the folder of git").join("bin/bash.exe");
    assert!(bash.is_file(), "no {}", bash.display());
    bash
}

/// Prints a line of the report right away.
pub fn note(line: &str) {
    let _ = writeln!(std::io::stderr(), "{line}");
}
