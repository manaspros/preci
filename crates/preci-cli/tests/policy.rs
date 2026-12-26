//! `preci policy`, through the real binary. GitHub is a fake `gh` (`policy/fake_gh.rs`)
//! with a local bare repo, and the org server is a small one in this file.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use axum::http::{HeaderMap, Method, StatusCode, Uri};
use preci_attest::bundle::{BundlePayload, open_bundle};
use preci_attest::dsse::Envelope;
use preci_attest::keys::SecretKey;
use preci_core::config::parse_config;
use preci_testkit::{preci_command, sandboxed};
use serde_json::{Value, json};
use tempfile::TempDir;

const SERVER: &str = "https://preci.acme.test";
const KEY_VAR: &str = "PRECI_BUNDLE_KEY";
const DAY: i64 = 24 * 60 * 60;

fn template() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../templates/policy-repo")
}

fn text(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn now() -> i64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    since.as_secs() as i64
}

fn with_identity(mut cmd: Command) -> Command {
    for who in ["AUTHOR", "COMMITTER"] {
        cmd.env(format!("GIT_{who}_NAME"), "preci test")
            .env(format!("GIT_{who}_EMAIL"), "test@preci.invalid");
    }
    cmd
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = with_identity(sandboxed("git"))
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {}", text(&out));
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

fn check(dir: &Path) -> Output {
    preci_command()
        .args(["policy", "check"])
        .arg(dir)
        .output()
        .unwrap()
}

/// Every file under `dir`, `.git` included.
fn files_under(dir: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            found.extend(files_under(&path));
        } else {
            found.push(path);
        }
    }
    found
}

/// The key as text and as the base64 after its prefix.
fn assert_no_key(key: &str, what: &str, content: &str) {
    let bare = key.strip_prefix("ed25519-secret:").unwrap();
    assert!(!content.contains(bare), "the key is in {what}");
}

// ---- a committed policy repo and the org server -----------------------------

const ORG: &str = "name: acme\nallow:\n  - [npm, test]\nchecks:\n  test:\n    run: [npm, test]\n";

struct PolicyRepo {
    dir: TempDir,
}

impl PolicyRepo {
    fn new(files: &[(&str, &str)]) -> Self {
        let repo = PolicyRepo {
            dir: tempfile::tempdir().unwrap(),
        };
        git(repo.path(), &["init", "-q", "-b", "main"]);
        git(repo.path(), &["config", "core.autocrlf", "false"]);
        for (path, content) in files {
            repo.write(path, content);
        }
        git(repo.path(), &["add", "-A"]);
        git(repo.path(), &["commit", "-q", "-m", "policy"]);
        repo
    }

    fn path(&self) -> &Path {
        self.dir.path()
    }

    fn write(&self, path: &str, content: &str) {
        let path = self.path().join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }

    fn out(&self) -> PathBuf {
        // Inside .git, so it isn't a file of the repo.
        self.path().join(".git/bundle.json")
    }

    fn release(&self, server: &str, version: &str, key: Option<&str>) -> Output {
        let mut cmd = preci_command();
        cmd.current_dir(self.path())
            .args(["policy", "release", "--version", version])
            .args(["--server", server, "--out"])
            .arg(self.out())
            .env_remove(KEY_VAR);
        if let Some(key) = key {
            cmd.env(KEY_VAR, key);
        }
        cmd.output().unwrap()
    }

    fn assert_nothing_written(&self, server: &OrgServer) {
        assert!(!self.out().exists(), "a bundle was written");
        assert_eq!(server.requests().len(), 0, "a bundle was sent");
    }
}

#[derive(Clone, Debug)]
struct Sent {
    method: Method,
    path: String,
    body: String,
}

/// Records what it gets, and always gives the same answer.
struct OrgServer {
    url: String,
    seen: Arc<Mutex<Vec<Sent>>>,
    _runtime: tokio::runtime::Runtime,
}

impl OrgServer {
    fn start(status: StatusCode, answer: Value) -> Self {
        let seen: Arc<Mutex<Vec<Sent>>> = Arc::default();
        let log = seen.clone();
        let app = axum::Router::new().fallback(move |method: Method, uri: Uri, body: String| {
            log.lock().unwrap().push(Sent {
                method,
                path: uri.path().to_string(),
                body,
            });
            let answer = answer.to_string();
            async move { (status, [("location", "/elsewhere")], answer) }
        });
        Self::serve(app, seen)
    }

    fn serve(app: axum::Router, seen: Arc<Mutex<Vec<Sent>>>) -> Self {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let listener = runtime
            .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
            .unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        runtime.spawn(async move { axum::serve(listener, app).await.unwrap() });
        OrgServer {
            url,
            seen,
            _runtime: runtime,
        }
    }

    /// Refuses with everything it was sent as the message.
    fn echoing() -> Self {
        let app = axum::Router::new().fallback(|headers: HeaderMap, body: String| async move {
            let message = format!("{headers:?} {body}");
            let answer = json!({"error": "echo", "message": message, "next": "Stop."});
            (StatusCode::BAD_REQUEST, answer.to_string())
        });
        Self::serve(app, Arc::default())
    }

    fn accepting() -> Self {
        Self::start(StatusCode::NO_CONTENT, Value::Null)
    }

    fn requests(&self) -> Vec<Sent> {
        self.seen.lock().unwrap().clone()
    }
}

// ---- check ------------------------------------------------------------------

#[test]
fn template_compiles() {
    let out = check(&template());
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
}

#[test]
fn check_uses_the_current_folder() {
    let repo = PolicyRepo::new(&[("org.yml", ORG)]);
    let out = preci_command()
        .args(["policy", "check"])
        .current_dir(repo.path())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
}

#[test]
fn check_lists_every_problem_with_its_file() {
    let evil = "checks:\n  fetch:\n    run: [curl, example.com]\n";
    let loose = "checks:\n  test:\n    run: [npm, test]\n    required: false\n";
    let rules = PolicyRepo::new(&[
        ("org.yml", ORG),
        ("teams/pay.yml", &format!("repos: [app]\n{evil}")),
        ("repos/app.yml", loose),
    ]);
    let out = check(rules.path());
    let said = text(&out);
    assert_eq!(out.status.code(), Some(1), "{said}");
    assert!(
        said.contains("teams/pay.yml") && said.contains("curl example.com"),
        "{said}"
    );
    assert!(
        said.contains("repos/app.yml") && said.contains("required"),
        "{said}"
    );

    // Files that can't be read are all listed too, each with the path as in the repo.
    let unreadable = PolicyRepo::new(&[
        ("org.yml", "name: acme\ncheks: {}\n"),
        ("teams/pay.yml", "repos: [app\n"),
        ("extra/other.yml", "checks: {}\n"),
    ]);
    let out = check(unreadable.path());
    let said = text(&out);
    assert_eq!(out.status.code(), Some(1), "{said}");
    for file in ["org.yml", "teams/pay.yml", "extra/other.yml"] {
        assert!(said.contains(file), "{file} is not named: {said}");
    }
    assert!(said.trim_end().ends_with("`preci policy check`."), "{said}");
}

#[test]
fn check_of_a_missing_folder_says_so() {
    let dir = tempfile::tempdir().unwrap();
    let out = check(&dir.path().join("nowhere"));
    assert_eq!(out.status.code(), Some(1));
    assert!(text(&out).contains("nowhere"), "{}", text(&out));
}

#[test]
fn check_prints_notes_and_passes() {
    let replaces = ORG.replace("[npm, test]\n", "[npm, test]\n    replaces: [ci/test]\n");
    let replaces = replaces.replacen(
        "  - [npm, test]\n    replaces: [ci/test]",
        "  - [npm, test]",
        1,
    );
    let repo = PolicyRepo::new(&[("org.yml", &replaces)]);
    let out = check(repo.path());
    let said = text(&out);
    assert_eq!(out.status.code(), Some(0), "{said}");
    assert!(
        said.contains("ci/test") && said.contains("hosted"),
        "{said}"
    );
}

// ---- release ----------------------------------------------------------------

#[test]
fn release_signs_with_run_number() {
    let repo = PolicyRepo::new(&[
        ("org.yml", ORG),
        ("teams/pay.yml", "repos: [app]\n"),
        ("README.md", "not policy\n"),
        (".github/workflows/release.yml", "on: push\n"),
    ]);
    let (key, server) = (SecretKey::generate(), OrgServer::accepting());
    let before = now();
    let out = repo.release(&server.url, "1007", Some(&key.expose_text()));
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));

    let written = fs::read_to_string(repo.out()).unwrap();
    let envelope: Envelope = serde_json::from_str(&written).unwrap();
    let bundle: BundlePayload = open_bundle(&envelope, &[key.public()], now(), 1007).unwrap();
    assert_eq!(bundle.version, 1007);
    assert_eq!(bundle.org, "acme");
    assert_eq!(bundle.server.as_deref(), Some(server.url.as_str()));
    assert_eq!(
        bundle.source_commit,
        git(repo.path(), &["rev-parse", "HEAD"])
    );
    assert!(bundle.issued_at >= before && bundle.issued_at <= now());
    assert_eq!(bundle.expires_at - bundle.issued_at, 30 * DAY);
    let files: Vec<&str> = bundle.files.keys().map(String::as_str).collect();
    assert_eq!(files, ["org.yml", "teams/pay.yml"]);
    assert_eq!(bundle.files["org.yml"], ORG);

    let sent = server.requests();
    assert_eq!(sent.len(), 1);
    assert_eq!(
        (&sent[0].method, sent[0].path.as_str()),
        (&Method::PUT, "/api/v1/bundles")
    );
    assert_eq!(
        serde_json::from_str::<Envelope>(&sent[0].body).unwrap(),
        envelope
    );
}

#[test]
fn release_refuses_uncommitted_policy() {
    let key = SecretKey::generate().expose_text();
    let server = OrgServer::accepting();
    let stricter = format!("{ORG}mode: block\n");
    let edited = |repo: &PolicyRepo| repo.write("org.yml", &stricter);
    let staged = |repo: &PolicyRepo| {
        repo.write("org.yml", &stricter);
        git(repo.path(), &["add", "org.yml"]);
    };
    let added = |repo: &PolicyRepo| repo.write("repos/app.yml", "mode: block\n");
    let ignored = |repo: &PolicyRepo| {
        repo.write(".git/info/exclude", "repos/\n");
        repo.write("repos/app.yml", "mode: block\n");
    };
    let deleted = |repo: &PolicyRepo| fs::remove_file(repo.path().join("teams/pay.yml")).unwrap();
    type Change<'a> = &'a dyn Fn(&PolicyRepo);
    let cases: [(&str, &str, Change); 5] = [
        ("edited", "org.yml", &edited),
        ("staged", "org.yml", &staged),
        ("added", "repos/app.yml", &added),
        ("ignored", "repos/app.yml", &ignored),
        ("deleted", "teams/pay.yml", &deleted),
    ];
    for (what, file, change) in cases {
        let repo = PolicyRepo::new(&[("org.yml", ORG), ("teams/pay.yml", "repos: [app]\n")]);
        change(&repo);
        let out = repo.release(&server.url, "7", Some(&key));
        let said = text(&out);
        assert_eq!(out.status.code(), Some(1), "{what}: {said}");
        assert!(said.contains(file), "{what}: {said}");
        repo.assert_nothing_written(&server);
    }
}

/// git reports a repo inside the repo as one folder, and says nothing about files that it was
/// told to skip.
#[test]
fn release_holds_only_what_is_in_the_commit() {
    let key = SecretKey::generate().expose_text();
    let server = OrgServer::accepting();

    let nested = PolicyRepo::new(&[("org.yml", ORG)]);
    nested.write("teams/pay.yml", "repos: [app]\n");
    let inner = nested.path().join("teams");
    git(&inner, &["init", "-q", "-b", "main"]);
    git(&inner, &["add", "-A"]);
    git(&inner, &["commit", "-q", "-m", "inner"]);
    let out = nested.release(&server.url, "7", Some(&key));
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    assert!(text(&out).contains("teams/pay.yml"), "{}", text(&out));
    nested.assert_nothing_written(&server);

    // The same as a submodule: reviewers see a commit id and no policy.
    git(nested.path(), &["add", "teams"]);
    git(nested.path(), &["commit", "-q", "-m", "submodule"]);
    let out = nested.release(&server.url, "7", Some(&key));
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    assert!(text(&out).contains("teams"), "{}", text(&out));
    nested.assert_nothing_written(&server);

    let skipped = PolicyRepo::new(&[("org.yml", ORG)]);
    let skip = ["update-index", "--skip-worktree", "org.yml"];
    git(skipped.path(), &skip);
    skipped.write("org.yml", &format!("{ORG}mode: block\n"));
    let out = skipped.release(&server.url, "7", Some(&key));
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    assert!(text(&out).contains("org.yml"), "{}", text(&out));
    skipped.assert_nothing_written(&server);
}

/// Review D: `check` guards the merge, so what it passes must be releasable.
#[test]
fn check_refuses_a_submodule_that_release_refuses() {
    let key = SecretKey::generate().expose_text();
    let server = OrgServer::accepting();
    let repo = PolicyRepo::new(&[("org.yml", ORG)]);
    let commit = git(repo.path(), &["rev-parse", "HEAD"]);
    let entry = format!("160000,{commit},teams/pay");
    git(
        repo.path(),
        &["update-index", "--add", "--cacheinfo", &entry],
    );
    git(repo.path(), &["commit", "-q", "-m", "submodule"]);
    // What `actions/checkout` leaves: an empty folder.
    fs::create_dir_all(repo.path().join("teams/pay")).unwrap();
    let checked = check(repo.path());
    let released = repo.release(&server.url, "7", Some(&key));
    assert_eq!(released.status.code(), Some(1), "{}", text(&released));
    assert_eq!(checked.status.code(), Some(1), "{}", text(&checked));
    assert!(text(&checked).contains("teams/pay"), "{}", text(&checked));

    git(repo.path(), &["rm", "-q", "--cached", "teams/pay"]);
    assert_eq!(check(repo.path()).status.code(), Some(0));
}

/// The bundle has the bytes of the commit, whatever line ends the working copy got.
#[test]
fn release_takes_the_committed_line_ends() {
    let policy = format!("# é\n{ORG}\n\n");
    let repo = PolicyRepo::new(&[("org.yml", &policy)]);
    git(repo.path(), &["config", "core.autocrlf", "true"]);
    repo.write("org.yml", &policy.replace('\n', "\r\n"));
    let (key, server) = (SecretKey::generate(), OrgServer::accepting());
    let out = repo.release(&server.url, "7", Some(&key.expose_text()));
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    let envelope: Envelope = serde_json::from_str(&server.requests()[0].body).unwrap();
    let bundle = open_bundle(&envelope, &[key.public()], now(), 7).unwrap();
    assert_eq!(bundle.files["org.yml"], policy);
}

#[test]
fn release_ignores_changes_that_are_not_policy() {
    let repo = PolicyRepo::new(&[("org.yml", ORG)]);
    repo.write("notes.txt", "hello\n");
    let server = OrgServer::accepting();
    let key = SecretKey::generate().expose_text();
    let out = repo.release(&server.url, "7", Some(&key));
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
}

#[test]
fn release_refuses_policy_with_problems() {
    let repo = PolicyRepo::new(&[
        ("org.yml", ORG),
        (
            "repos/app.yml",
            "checks:\n  x:\n    run: [curl, example.com]\n",
        ),
    ]);
    let server = OrgServer::accepting();
    let key = SecretKey::generate().expose_text();
    let out = repo.release(&server.url, "7", Some(&key));
    assert_eq!(out.status.code(), Some(1));
    assert!(text(&out).contains("repos/app.yml"), "{}", text(&out));
    repo.assert_nothing_written(&server);
}

#[test]
fn missing_key_says_what_to_set() {
    let repo = PolicyRepo::new(&[("org.yml", ORG)]);
    let server = OrgServer::accepting();
    for key in [None, Some("")] {
        let out = repo.release(&server.url, "7", key);
        let said = text(&out);
        assert_eq!(out.status.code(), Some(1), "{said}");
        assert!(said.contains(KEY_VAR), "{said}");
        assert!(said.contains("preci policy key"), "{said}");
    }
    repo.assert_nothing_written(&server);
}

#[test]
fn release_reports_what_the_server_said() {
    let repo = PolicyRepo::new(&[("org.yml", ORG)]);
    let key = SecretKey::generate().expose_text();
    let refusal = json!({
        "error": "unknown_key",
        "message": "No registered key signed this.\n::error::fake",
        "next": "Add the key",
    });
    let server = OrgServer::start(StatusCode::FORBIDDEN, refusal);
    let out = repo.release(&server.url, "7", Some(&key));
    let said = text(&out);
    assert_eq!(out.status.code(), Some(1), "{said}");
    assert!(said.contains("No registered key signed this.") && said.contains("Add the key"));
    // GitHub Actions obeys log lines that start with `::`.
    assert!(!said.lines().any(|l| l.starts_with("::")), "{said}");

    // A redirect is not a success, and isn't followed.
    let server = OrgServer::start(StatusCode::TEMPORARY_REDIRECT, Value::Null);
    let out = repo.release(&server.url, "7", Some(&key));
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    assert_eq!(server.requests().len(), 1);
}

#[test]
fn release_needs_https_and_a_server_that_answers() {
    let repo = PolicyRepo::new(&[("org.yml", ORG)]);
    let key = SecretKey::generate().expose_text();
    for url in [
        "http://preci.acme.test",
        "ftp://x.test",
        "nonsense",
        "https://u:p@x.test",
    ] {
        let out = repo.release(url, "7", Some(&key));
        assert_eq!(out.status.code(), Some(1), "{url}: {}", text(&out));
        assert!(!repo.out().exists(), "{url}");
    }
    let out = repo.release("https://u:hunter2@x.test", "7", Some(&key));
    assert!(!text(&out).contains("hunter2"), "{}", text(&out));

    // TLS is set up, and a server that doesn't speak it is not trusted.
    let plain = OrgServer::accepting();
    let url = plain.url.replace("http://", "https://");
    let out = repo.release(&url, "7", Some(&key));
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    assert!(
        text(&out).contains("could not be reached"),
        "{}",
        text(&out)
    );

    // A port that was free a moment ago.
    let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", free.local_addr().unwrap());
    drop(free);
    let out = repo.release(&url, "7", Some(&key));
    assert_eq!(out.status.code(), Some(1));
    assert!(
        text(&out).contains("could not be reached"),
        "{}",
        text(&out)
    );
}

// ---- init -------------------------------------------------------------------

/// The fake `gh`, compiled once per test process.
fn fake_gh() -> &'static Path {
    static BUILT: OnceLock<(TempDir, PathBuf)> = OnceLock::new();
    let (_, path) = BUILT.get_or_init(|| {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir
            .path()
            .join(format!("gh{}", std::env::consts::EXE_SUFFIX));
        let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/policy/fake_gh.rs");
        let out = Command::new("rustc")
            .args(["--edition", "2024", "-o"])
            .arg(&exe)
            .arg(source)
            .output()
            .expect("run rustc");
        assert!(out.status.success(), "{}", preci_testkit::told(&out));
        (dir, exe)
    });
    path
}

/// A folder to run `init` in, with `gh` first on PATH.
struct Desk {
    dir: TempDir,
}

impl Desk {
    fn new() -> Self {
        Self::with_gh(fake_gh())
    }

    fn with_gh(gh: &Path) -> Self {
        let dir = tempfile::tempdir().unwrap();
        for sub in ["bin", "gh", "work"] {
            fs::create_dir(dir.path().join(sub)).unwrap();
        }
        // What the fake `gh repo create` gives as the repo on GitHub.
        git(
            &dir.path().join("gh"),
            &["init", "-q", "--bare", "-b", "main", "remote.git"],
        );
        let name = format!("gh{}", std::env::consts::EXE_SUFFIX);
        preci_testkit::install_program(gh, dir.path().join("bin").join(name));
        Desk { dir }
    }

    fn preci(&self, args: &[&str]) -> Command {
        let mut path = vec![self.dir.path().join("bin")];
        path.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap()));
        let mut cmd = with_identity(preci_command());
        cmd.current_dir(self.dir.path().join("work"))
            .env("PATH", std::env::join_paths(path).unwrap())
            .env("FAKE_GH_DIR", self.dir.path().join("gh"))
            .env_remove("PRECI_STUB_GITHUB")
            .args(args);
        cmd
    }

    fn init(&self, more: &[&str]) -> Command {
        let mut cmd = self.preci(&["policy", "init", "acme/policy", "--server", SERVER]);
        cmd.args(more);
        cmd
    }

    fn repo(&self) -> PathBuf {
        self.dir.path().join("work/policy")
    }

    fn calls(&self) -> Vec<String> {
        let calls = fs::read_to_string(self.dir.path().join("gh/calls.txt"));
        calls
            .unwrap_or_default()
            .lines()
            .map(String::from)
            .collect()
    }

    /// The position of the first call that starts with `start`.
    fn call(&self, start: &str) -> usize {
        let calls = self.calls();
        let found = calls.iter().position(|c| c.starts_with(start));
        found.unwrap_or_else(|| panic!("no `gh {start}` in {calls:#?}"))
    }

    fn stdin_of(&self, start: &str) -> String {
        let file = format!("gh/stdin-{}.txt", self.call(start));
        fs::read_to_string(self.dir.path().join(file)).unwrap()
    }

    /// The secret key that `gh` was given.
    fn key(&self) -> String {
        self.stdin_of("secret set")
    }
}

#[test]
fn init_puts_key_in_secret_not_in_repo() {
    let desk = Desk::new();
    let out = desk.init(&[]).output().unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));

    let key = desk.key();
    SecretKey::parse(&key).expect("gh got a whole key");
    assert_eq!(
        desk.calls()[desk.call("secret set")],
        "secret set PRECI_BUNDLE_KEY --env release --repo acme/policy"
    );
    assert_no_key(&key, "gh's arguments", &desk.calls().join("\n"));

    // Nor anywhere under the work folder, preci's home or the pushed repo.
    for dir in [
        desk.dir.path().join("work"),
        desk.dir.path().join("gh/remote.git"),
    ] {
        for file in files_under(&dir) {
            let content = String::from_utf8_lossy(&fs::read(&file).unwrap()).into_owned();
            assert_no_key(&key, &file.display().to_string(), &content);
        }
    }
    let history = git(&desk.repo(), &["log", "--all", "-p"]);
    assert_no_key(&key, "the history", &history);
}

const REVIEW_RULE: &str = r#"[{"type":"deletion"},{"type":"pull_request","parameters":{"required_approving_review_count":1,"require_code_owner_review":true}}]"#;
const NO_REVIEW_RULE: &str = r#"[{"type":"pull_request","parameters":{"required_approving_review_count":0,"require_code_owner_review":false}}]"#;

#[test]
fn init_warns_while_nobody_has_to_review_the_policy() {
    for (rules, warns) in [("[]", true), (NO_REVIEW_RULE, true), (REVIEW_RULE, false)] {
        let desk = Desk::new();
        let out = desk.init(&[]).env("FAKE_GH_RULES", rules).output().unwrap();
        let said = text(&out);
        assert_eq!(out.status.code(), Some(0), "{said}");
        assert_eq!(said.contains("requires a review"), warns, "{rules}: {said}");
    }
}

#[test]
fn release_warns_while_nobody_has_to_review_the_policy() {
    let server = OrgServer::accepting();
    let repo = PolicyRepo::new(&[("org.yml", ORG)]);
    let desk = Desk::new();
    let release = |set: (&str, &str)| {
        let mut cmd = desk.preci(&["policy", "release", "--version", "7", "--server"]);
        cmd.args([&server.url, "--repo", "acme/policy"])
            .current_dir(repo.path())
            .env(KEY_VAR, SecretKey::generate().expose_text())
            .env(set.0, set.1);
        let out = cmd.output().unwrap();
        // The policy is released all the same.
        assert_eq!(out.status.code(), Some(0), "{}", text(&out));
        text(&out)
    };
    let said = release(("FAKE_GH_RULES", "[]"));
    // GitHub shows a line that starts like this on the page of the run.
    let warning = said.lines().find(|l| l.starts_with("::warning"));
    let warning = warning.unwrap_or_else(|| panic!("{said}"));
    assert!(warning.contains("requires a review"), "{said}");
    assert!(warning.contains("acme/policy/settings/rules"), "{said}");
    assert!(!release(("FAKE_GH_RULES", REVIEW_RULE)).contains("::warning"));
    let said = release(("FAKE_GH_FAIL", "rules/branches"));
    assert!(said.contains("could not ask GitHub"), "{said}");
}

#[test]
fn check_lists_the_repos_that_team_files_reach() {
    let repo = PolicyRepo::new(&[("org.yml", ORG), ("teams/pay.yml", "repos: [app, web]\n")]);
    let said = text(&check(repo.path()));
    let line = "- teams/pay.yml: github.com/acme/app, github.com/acme/web";
    assert!(said.contains(line), "{said}");
}

#[test]
fn only_main_can_use_the_key() {
    let desk = Desk::new();
    let out = desk.init(&[]).output().unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    let env = "repos/acme/policy/environments/release";
    let limits: Value =
        serde_json::from_str(&desk.stdin_of(&format!("api --method PUT {env}"))).unwrap();
    let want = json!({"protected_branches": false, "custom_branch_policies": true});
    assert_eq!(limits, json!({"deployment_branch_policy": want}));
    let main: Value = serde_json::from_str(&desk.stdin_of("api --method POST")).unwrap();
    assert_eq!(main, json!({"name": "main", "type": "branch"}));
    assert!(desk.call("api --method POST") < desk.call("secret set"));
}

#[test]
fn key_is_not_given_to_an_open_environment() {
    // GitHub refuses the limit, as it does for private repos on the free plan.
    let desk = Desk::new();
    let mut init = desk.init(&[]);
    let out = init.env("FAKE_GH_FAIL", "--method PUT").output().unwrap();
    let said = text(&out);
    assert_eq!(out.status.code(), Some(1), "{said}");
    assert!(
        !desk.calls().iter().any(|c| c.starts_with("secret")),
        "{said}"
    );
    assert!(said.contains("preci policy key acme/policy"), "{said}");

    // The environment exists and any branch can use it.
    let desk = Desk::new();
    let mut key = desk.preci(&["policy", "key", "acme/policy", "--server", SERVER]);
    let out = key.env("FAKE_GH_ENV", "null").output().unwrap();
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    assert!(!desk.calls().iter().any(|c| c.starts_with("secret")));
}

#[test]
fn a_new_key_keeps_the_environment_as_it_is() {
    let desk = Desk::new();
    let policy = r#"{"custom_branch_policies":true,"protected_branches":false}"#;
    let out = desk
        .preci(&["policy", "key", "acme/policy", "--server", SERVER])
        .env("FAKE_GH_ENV", policy)
        .env("FAKE_GH_BRANCHES", rules(&[("main", "branch")]))
        .output()
        .unwrap();
    let said = text(&out);
    assert_eq!(out.status.code(), Some(0), "{said}");
    // Setting it again would drop the reviewers someone added.
    assert!(!desk.calls().iter().any(|c| c.contains("--method")));
    let key = desk.key();
    assert_no_key(&key, "the output", &said);
    let public = SecretKey::parse(&key).unwrap().public();
    let order = [&public.to_string(), "gh workflow run", "remove the old key"];
    let places: Vec<usize> = order.iter().map(|part| said.find(part).unwrap()).collect();
    assert!(places.is_sorted(), "{said}");
}

/// Review 2026-12-24. After setup the server has no page that takes a key: `/` only says that admins
/// run `preci-server admin`. So the next step has to name that command.
#[test]
fn a_new_key_says_how_to_add_it_to_the_server() {
    let desk = Desk::new();
    let policy = r#"{"custom_branch_policies":true,"protected_branches":false}"#;
    let out = desk
        .preci(&["policy", "key", "acme/policy", "--server", SERVER])
        .env("FAKE_GH_ENV", policy)
        .env("FAKE_GH_BRANCHES", rules(&[("main", "branch")]))
        .output()
        .unwrap();
    let said = text(&out);
    assert_eq!(out.status.code(), Some(0), "{said}");
    assert!(
        said.contains("preci-server admin signing-keys add"),
        "{said}"
    );
}

/// GitHub's list of what may use an environment.
fn rules(rules: &[(&str, &str)]) -> String {
    let rules: Vec<Value> = rules
        .iter()
        .map(|(name, kind)| json!({"name": name, "type": kind}))
        .collect();
    json!({"total_count": rules.len(), "branch_policies": rules}).to_string()
}

#[test]
fn no_key_for_an_environment_that_others_can_use() {
    const CUSTOM: &str = r#"{"custom_branch_policies":true,"protected_branches":false}"#;
    const PROTECTED: &str = r#"{"custom_branch_policies":false,"protected_branches":true}"#;
    let main = ("main", "branch");
    let many: Vec<String> = (0..120).map(|n| format!("b{n}")).collect();
    let many: Vec<(&str, &str)> = many.iter().map(|n| (n.as_str(), "branch")).collect();
    for (limit, listed, named) in [
        (CUSTOM, rules(&[main, ("*", "branch")]), "`*`"),
        (
            CUSTOM,
            rules(&[main, ("release/*", "branch")]),
            "`release/*`",
        ),
        (CUSTOM, rules(&[main, ("v*", "tag")]), "`v*`"),
        // Only the branch counts. Anyone with write access can push a tag called main.
        (CUSTOM, rules(&[("main", "tag")]), "tag `main`"),
        (CUSTOM, rules(&[("dev", "branch")]), "`dev`"),
        (CUSTOM, rules(&many), "`b0`"),
        // GitHub lets every branch in while no branch is protected.
        (PROTECTED, rules(&[]), "`main`"),
        ("{}", rules(&[main]), "`main`"),
    ] {
        let desk = Desk::new();
        let out = desk
            .preci(&["policy", "key", "acme/policy", "--server", SERVER])
            .env("FAKE_GH_ENV", limit)
            .env("FAKE_GH_BRANCHES", &listed)
            .output()
            .unwrap();
        let said = text(&out);
        assert_eq!(out.status.code(), Some(1), "{listed}: {said}");
        assert!(said.contains(named), "{listed}: {said}");
        let calls = desk.calls();
        let changes = |c: &String| c.starts_with("secret") || c.contains("--method");
        assert!(!calls.iter().any(changes), "{calls:?}");
    }

    // Fine: `main` is protected, or the list is still empty and gets `main`.
    let desk = Desk::new();
    let out = desk
        .preci(&["policy", "key", "acme/policy", "--server", SERVER])
        .env("FAKE_GH_ENV", PROTECTED)
        .env("FAKE_GH_PROTECTED", "main")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    assert!(!desk.calls().iter().any(|c| c.contains("--method")));
    let desk = Desk::new();
    let out = desk
        .preci(&["policy", "key", "acme/policy", "--server", SERVER])
        .env("FAKE_GH_ENV", CUSTOM)
        .env("FAKE_GH_BRANCHES", rules(&[]))
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    assert!(desk.call("api --method POST") < desk.call("secret set"));
}

#[test]
fn key_never_printed() {
    let desk = Desk::new();
    let out = desk.init(&[]).output().unwrap();
    assert_no_key(&desk.key(), "the output of init", &text(&out));

    // Also when the step that gets the key fails.
    let desk = Desk::new();
    let mut init = desk.init(&[]);
    let out = init.env("FAKE_GH_FAIL", "secret set").output().unwrap();
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    assert_no_key(&desk.key(), "the output of a failed init", &text(&out));
    let mut again = desk.preci(&["policy", "key", "acme/policy", "--server", SERVER]);
    let out = again.env("FAKE_GH_FAIL", "secret set").output().unwrap();
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    assert!(text(&out).contains("nothing was saved"), "{}", text(&out));
    for file in files_under(&desk.dir.path().join("gh")) {
        let name = file.file_name().unwrap().to_string_lossy().into_owned();
        let content = fs::read_to_string(&file).unwrap_or_default();
        if name.starts_with("stdin-") && content.starts_with("ed25519-secret:") {
            assert_no_key(&content, "the output of a failed key", &text(&out));
        }
    }

    let repo = PolicyRepo::new(&[("org.yml", ORG)]);
    let key = SecretKey::generate().expose_text();
    let good = OrgServer::accepting();
    // A server that sends the request back, headers included, as its error message.
    let echo = OrgServer::echoing();
    for server in [&good, &echo] {
        let out = repo.release(&server.url, "7", Some(&key));
        assert_no_key(&key, "the output of release", &text(&out));
        let echoed = text(&out).contains("signatures");
        assert_eq!(echoed, server.url == echo.url, "{}", text(&out));
    }
    assert_no_key(&key, "the request", &good.requests()[0].body);
    assert_no_key(&key, "the bundle", &fs::read_to_string(repo.out()).unwrap());

    // A key that was cut short when it was pasted.
    let cut = &key[..key.len() - 4];
    let out = repo.release(&good.url, "7", Some(cut));
    assert_eq!(out.status.code(), Some(1));
    assert!(
        !text(&out).contains(&cut[15..]),
        "part of the key was printed"
    );
}

#[test]
fn init_prints_public_key_and_org_block() {
    let desk = Desk::new();
    let out = desk.init(&[]).output().unwrap();
    let said = String::from_utf8(out.stdout).unwrap();
    let public = SecretKey::parse(&desk.key()).unwrap().public();
    assert!(said.contains(&public.fingerprint()), "{said}");

    let start = said.find("org:").expect("an org block");
    let block: Vec<&str> = said[start..]
        .lines()
        .take_while(|l| !l.is_empty())
        .collect();
    let config = parse_config(&block.join("\n")).expect("the block can be pasted");
    let org = config.org.unwrap();
    assert_eq!(org.server, SERVER);
    assert_eq!(org.bundle_keys, [public.to_string()]);
    // Losing the key is not the end: it says what to do.
    assert!(said.contains("no other copy"), "{said}");
    assert!(
        said.trim_end()
            .ends_with("`gh workflow run release.yml --repo acme/policy`."),
        "{said}"
    );
}

#[test]
fn init_makes_a_repo_that_compiles_and_is_pushed() {
    let desk = Desk::new();
    let out = desk.init(&[]).output().unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    let repo = desk.repo();
    let out = check(&repo);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));

    assert_eq!(git(&repo, &["status", "--porcelain"]), "");
    let head = git(&repo, &["rev-parse", "HEAD"]);
    assert_eq!(git(&repo, &["rev-parse", "origin/main"]), head);
    // The server doesn't know the key yet, so the first push must not start a release.
    let message = git(&repo, &["log", "-1", "--format=%B"]);
    assert!(
        message.contains("[skip ci]") && message.contains("Signed-off-by:"),
        "{message}"
    );

    for file in files_under(&repo) {
        if file.starts_with(repo.join(".git")) {
            continue;
        }
        let content = fs::read_to_string(&file).unwrap();
        for left in ["your-org", "preci.example.com", "\"0.0.0\"", "\r"] {
            assert!(
                !content.contains(left),
                "{left:?} is left in {}",
                file.display()
            );
        }
    }
    let release = fs::read_to_string(repo.join(".github/workflows/release.yml")).unwrap();
    assert!(
        release.contains(&format!("PRECI_SERVER: \"{SERVER}\"")),
        "{release}"
    );
    let version = env!("CARGO_PKG_VERSION");
    assert!(
        release.contains(&format!("PRECI_VERSION: \"{version}\"")),
        "{release}"
    );
}

#[test]
fn no_key_is_made_when_the_push_fails() {
    // Its public half would never be shown.
    let desk = Desk::new();
    let remote = desk.dir.path().join("gh/remote.git");
    git(&remote, &["config", "receive.maxInputSize", "1"]);
    let out = desk.init(&[]).output().unwrap();
    let said = text(&out);
    assert_eq!(out.status.code(), Some(1), "{said}");
    assert!(said.contains("were not pushed"), "{said}");
    assert!(said.contains("preci policy key acme/policy"), "{said}");
    assert!(!desk.calls().iter().any(|c| c.starts_with("secret")));
}

#[test]
fn no_create_touches_nothing_on_github() {
    let desk = Desk::new();
    let out = desk
        .init(&["--no-create", "--dir", "my policy"])
        .output()
        .unwrap();
    let said = text(&out);
    assert_eq!(out.status.code(), Some(0), "{said}");
    assert_eq!(desk.calls(), [""; 0]);
    for command in [
        "gh repo create acme/policy --private --source",
        "preci policy key acme/policy --server https://preci.acme.test",
        "git -C \"my policy\" push -u origin main",
    ] {
        assert!(said.contains(command), "{command}: {said}");
    }
    let out = check(&desk.dir.path().join("work/my policy"));
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
}

#[test]
fn init_refuses_before_it_changes_anything() {
    let desk = Desk::new();
    fs::create_dir(desk.repo()).unwrap();
    fs::write(desk.repo().join("mine.txt"), "mine").unwrap();
    let out = desk.init(&[]).output().unwrap();
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    assert_eq!(files_under(&desk.repo()).len(), 1);
    assert!(!desk.calls().iter().any(|c| c.starts_with("repo")));

    let desk = Desk::new();
    for repo in [
        "policy",
        "acme/policy/x",
        "/policy",
        "-acme/policy",
        "acme/po licy",
        "a\"b/c",
    ] {
        let args = ["policy", "init", "--server", SERVER, "--", repo];
        let out = desk.preci(&args).output().unwrap();
        assert_eq!(out.status.code(), Some(1), "{repo}: {}", text(&out));
    }
    let args = [
        "policy",
        "init",
        "acme/policy",
        "--server",
        "http://preci.acme.test",
    ];
    assert_eq!(desk.preci(&args).output().unwrap().status.code(), Some(1));
    assert_eq!(desk.calls(), [""; 0]);
    assert!(!desk.repo().exists());
}

#[test]
fn init_without_a_login_says_how() {
    // The shared stub knows `gh auth status`, and is logged out without PRECI_STUB_GITHUB.
    let desk = Desk::with_gh(&preci_stubs::gh_path());
    let out = desk.init(&[]).output().unwrap();
    let said = text(&out);
    assert_eq!(out.status.code(), Some(1), "{said}");
    assert!(said.trim_end().ends_with("`gh auth login`."), "{said}");
    assert!(!desk.repo().exists());
}

// ---- the template's workflows -----------------------------------------------

fn workflow(name: &str) -> (String, Value) {
    let path = template().join(".github/workflows").join(name);
    let text = fs::read_to_string(path).unwrap();
    let parsed = serde_norway::from_str(&text).unwrap();
    (text, parsed)
}

fn read_only() -> Value {
    json!({"contents": "read", "attestations": "read"})
}

/// The release files can be replaced, and the signing key goes to what is installed. So nothing
/// that was downloaded may run or be unpacked before GitHub's record of the build is checked.
fn assert_verified_install(job: &Value) {
    let steps = job["steps"].as_array().unwrap();
    let install: Vec<&Value> = steps
        .iter()
        .filter(|step| step["run"].as_str().is_some_and(|run| run.contains("curl")))
        .collect();
    assert_eq!(install.len(), 1);
    let run = install[0]["run"].as_str().unwrap();
    // Not `sh`, which would go on after a failed command.
    assert_eq!(install[0]["shell"], "bash");
    assert_eq!(
        install[0]["env"],
        json!({"GH_TOKEN": "${{ github.token }}"})
    );
    let at = |part: &str| run.find(part).unwrap_or_else(|| panic!("no {part}: {run}"));
    assert!(at("curl ") < at("gh attestation verify"));
    assert!(at("gh attestation verify") < at("tar "));
    for flag in [
        "--repo manaspros/preci",
        "--signer-workflow manaspros/preci/.github/workflows/release.yml",
        "--source-ref \"refs/tags/v$PRECI_VERSION\"",
        "--deny-self-hosted-runners",
    ] {
        assert!(run.contains(flag), "{flag}: {run}");
    }
    for never in ["| sh", "| bash", "install.sh", "|| ", "set +e"] {
        assert!(!run.contains(never), "{never}: {run}");
    }
}

#[test]
fn pull_request_workflow_has_no_secrets() {
    let (text, check) = workflow("check.yml");
    // Every trigger, so that `pull_request_target` can't be added next to it.
    assert_eq!(check["on"], "pull_request");
    assert!(!text.contains("secrets"), "{text}");
    assert!(!check.to_string().contains("secrets."));
    assert_eq!(check["permissions"], read_only());
    assert_verified_install(&check["jobs"]["check"]);
    assert_eq!(check["jobs"]["check"].get("environment"), None);
    assert!(check.to_string().contains("preci policy check"));
}

#[test]
fn release_workflow_gives_the_key_to_one_step() {
    let (text, release) = workflow("release.yml");
    let on = release["on"].as_object().unwrap();
    let triggers: Vec<&String> = on.keys().collect();
    assert_eq!(triggers, ["push", "schedule", "workflow_dispatch"]);
    assert_eq!(on["push"], json!({"branches": ["main"]}));
    assert_eq!(release["concurrency"], "preci-release");
    assert_eq!(release["permissions"], read_only());
    let job = &release["jobs"]["release"];
    assert_verified_install(job);
    assert_eq!(job["environment"], "release");
    assert_eq!(text.matches("secrets.").count(), 1);

    let steps = job["steps"].as_array().unwrap();
    let last = steps.last().unwrap();
    assert_eq!(last["env"][KEY_VAR], "${{ secrets.PRECI_BUNDLE_KEY }}");
    let run = last["run"].as_str().unwrap();
    assert!(
        run.contains("$((PRECI_VERSION_BASE + GITHUB_RUN_NUMBER))"),
        "{run}"
    );
    assert!(!run.contains("${{") && !run.contains(KEY_VAR), "{run}");
    assert_eq!(steps[steps.len() - 2]["run"], "preci policy check");
}

// ---- quarantine --------------------------------------------------------------

fn day(offset: i64) -> String {
    let date = time::OffsetDateTime::from_unix_timestamp(now() + offset * DAY)
        .unwrap()
        .date();
    let month = u8::from(date.month());
    format!("{:04}-{month:02}-{:02}", date.year(), date.day())
}

fn quarantine(dir: &Path, test: &str, check: &str) -> Output {
    preci_command()
        .current_dir(dir)
        .args(["quarantine", "add", test, "--check", check])
        .args(["--repo", "acme/App", "--days", "14"])
        .args(["--reason", "Clock: \"drifts\""])
        .output()
        .unwrap()
}

#[test]
fn quarantine_add_then_policy_check_passes() {
    let name = "auth › it's \"quoted\" # {odd}: yes";
    let template = fs::read_to_string(template().join("quarantine.yml")).unwrap();
    // A new file, the template's, one with entries in another indentation, and Windows line ends.
    let listed = format!(
        "# kept\nquarantine:\n- repo: app\n  check: test\n  test: old\n  until: {}\n  reason: r\n",
        day(3)
    );
    for before in [
        None,
        Some(template.clone()),
        Some(listed.clone()),
        Some(listed.replace('\n', "\r\n")),
    ] {
        let repo = PolicyRepo::new(&[("org.yml", ORG)]);
        if let Some(before) = &before {
            repo.write("quarantine.yml", before);
        }
        let first = quarantine(repo.path(), name, "test");
        let said = text(&first);
        assert_eq!(first.status.code(), Some(0), "{said}");
        assert!(said.trim_end().ends_with("`preci propose`."), "{said}");
        let second = quarantine(repo.path(), "another one", "test");
        assert_eq!(second.status.code(), Some(0), "{}", text(&second));

        let out = check(repo.path());
        let said = text(&out);
        assert_eq!(out.status.code(), Some(0), "{said}");
        for part in [name, "another one", "acme/app", &day(14)] {
            assert!(said.contains(part), "no {part} in: {said}");
        }
        let after = fs::read_to_string(repo.path().join("quarantine.yml")).unwrap();
        if before.as_ref().is_some_and(|b| b.contains("# kept")) {
            assert!(after.starts_with(before.as_ref().unwrap()), "{after}");
        }
        let lone = after.replace("\r\n", "").contains('\n');
        assert!(
            !after.contains("\r\n") || !lone,
            "mixed line ends: {after:?}"
        );

        // Listed already.
        let again = quarantine(repo.path(), name, "test");
        assert_eq!(again.status.code(), Some(1));
        assert!(text(&again).contains(&day(14)), "{}", text(&again));
        assert_eq!(
            fs::read_to_string(repo.path().join("quarantine.yml")).unwrap(),
            after
        );
    }
}

#[test]
fn quarantine_add_changes_nothing_when_it_cannot_count() {
    let repo = PolicyRepo::new(&[("org.yml", ORG)]);
    let flow = format!(
        "quarantine: [{{repo: app, check: test, test: old, until: {}, reason: r}}]\n",
        day(3)
    );
    for (test, check, file, part) in [
        ("a", "unit", None, "`unit`"),
        ("auth*", "test", None, "auth*"),
        ("a", "test", Some(flow.as_str()), "by hand"),
        ("a", "test", Some("quarantine: 7\n"), "quarantine.yml"),
    ] {
        let path = repo.path().join("quarantine.yml");
        if let Some(file) = file {
            fs::write(&path, file).unwrap();
        }
        let out = quarantine(repo.path(), test, check);
        let said = text(&out);
        assert_eq!(out.status.code(), Some(1), "{said}");
        assert!(said.contains(part), "{said}");
        assert_eq!(fs::read_to_string(&path).ok().as_deref(), file);
    }
    let too_long = preci_command()
        .current_dir(repo.path())
        .args(["quarantine", "add", "a", "--check", "test", "--repo", "a/b"])
        .args(["--days", "31", "--reason", "r"])
        .output()
        .unwrap();
    assert_eq!(too_long.status.code(), Some(2), "{}", text(&too_long));
}

#[test]
fn quarantine_add_elsewhere_prints_the_lines() {
    let dir = tempfile::tempdir().unwrap();
    let out = quarantine(dir.path(), "a › b", "test");
    let said = text(&out);
    assert_eq!(out.status.code(), Some(0), "{said}");
    for part in [
        "Nothing was changed",
        "quarantine.yml",
        "a › b",
        &day(14),
        "`preci propose`",
    ] {
        assert!(said.contains(part), "no {part} in: {said}");
    }
    assert_eq!(files_under(dir.path()), Vec::<PathBuf>::new());
}

#[test]
fn check_names_loosened_phase_3_fields_and_bad_conditions() {
    let repo = PolicyRepo::new(&[
        ("org.yml", ORG),
        (
            "repos/app.yml",
            "checks:\n  test: {run: [npm, test], when: 'files.size() > 0', host: {labels: [x]}}\n  own: {run: [npm, test], when: 'files.'}\n",
        ),
        (
            "quarantine.yml",
            &format!(
                "quarantine: [{{repo: app, check: test, test: a, until: {}, reason: r}}]\n",
                day(40)
            ),
        ),
    ]);
    let out = check(repo.path());
    let said = text(&out);
    assert_eq!(out.status.code(), Some(1), "{said}");
    for part in [
        "4 problems",
        "changes `when`",
        "changes `host`",
        "`when` of check `own`",
        "40 days",
    ] {
        assert!(said.contains(part), "no {part} in: {said}");
    }
}

#[test]
fn check_and_release_print_full_names() {
    let repo = PolicyRepo::new(&[
        ("org.yml", ORG),
        ("teams/pay.yml", "repos: [app, gitlab.com/acme/app]\n"),
        ("repos/ghe.acme.test/acme/api.yml", ""),
    ]);
    let server = OrgServer::accepting();
    let key = SecretKey::generate().expose_text();
    let released = repo.release(&server.url, "7", Some(&key));
    for out in [check(repo.path()), released] {
        let said = text(&out);
        assert_eq!(out.status.code(), Some(0), "{said}");
        for line in [
            "teams/pay.yml is for github.com/acme/app, gitlab.com/acme/app",
            "repos/ghe.acme.test/acme/api.yml is for ghe.acme.test/acme/api",
        ] {
            assert!(said.contains(line), "no {line} in: {said}");
        }
    }
}

/// A bare name means github.com, also for an org that has only GitHub Enterprise Server.
#[test]
fn check_says_how_to_name_repos_of_the_policy_repos_own_host() {
    let repo = PolicyRepo::new(&[
        ("org.yml", ORG),
        ("teams/pay.yml", "repos: [app]\n"),
        ("repos/api.yml", ""),
    ]);
    let ways = [
        "`- ghe.acme.test/acme/app` in teams/pay.yml",
        "repos/ghe.acme.test/acme/api.yml",
    ];
    let hinted = |url: &str| {
        git(repo.path(), &["config", "remote.origin.url", url]);
        let out = check(repo.path());
        let said = text(&out);
        assert_eq!(out.status.code(), Some(0), "{said}");
        ways.map(|way| said.contains(way))
    };
    assert_eq!(
        hinted("https://ghe.acme.test/acme/policy.git"),
        [true, true]
    );
    assert_eq!(hinted("https://github.com/acme/policy.git"), [false, false]);
}
