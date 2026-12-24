//! `preci-server admin`: what an admin does on the server's own machine. These run the real
//! program against the database of a server.

use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use preci_attest::keys::SecretKey;
use preci_server::clock::SystemClock;
use preci_server::settings::{self, Urls};
use preci_server::store::open_sqlite;
use preci_server::{App, router, vals};
use preci_stubs::gitlab::StubGitlab;
use serde_json::{Value, json};
use tower::ServiceExt;

const PUBLIC: &str = "http://127.0.0.1:8787";

struct Server {
    folder: tempfile::TempDir,
    app: App,
}

fn server() -> Server {
    let folder = tempfile::tempdir().unwrap();
    let store = open_sqlite(&folder.path().join("preci.db")).unwrap();
    let urls = Urls::new(PUBLIC).unwrap();
    let app = App::new(store, Arc::new(SystemClock), urls).unwrap();
    Server { folder, app }
}

struct Ran {
    ok: bool,
    out: String,
    err: String,
}

fn run_in(data: &Path, args: &[&str], stdin: &str) -> Ran {
    let mut child = Command::new(env!("CARGO_BIN_EXE_preci-server"))
        .env_remove("PRECI_DATABASE_URL")
        .env("PRECI_DATA", data)
        .env("PRECI_PUBLIC_URL", PUBLIC)
        .arg("admin")
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // A command that reads nothing may be gone already.
    let _ = child.stdin.take().unwrap().write_all(stdin.as_bytes());
    let done = child.wait_with_output().unwrap();
    Ran {
        ok: done.status.success(),
        out: String::from_utf8_lossy(&done.stdout).into_owned(),
        err: String::from_utf8_lossy(&done.stderr).into_owned(),
    }
}

impl Server {
    fn run(&self, args: &[&str]) -> String {
        self.with(args, "")
    }

    fn with(&self, args: &[&str], stdin: &str) -> String {
        let ran = run_in(self.folder.path(), args, stdin);
        assert!(ran.ok, "{args:?}: {}{}", ran.out, ran.err);
        ran.out
    }

    fn refused(&self, args: &[&str], stdin: &str) -> String {
        let ran = run_in(self.folder.path(), args, stdin);
        assert!(!ran.ok, "{args:?} worked: {}", ran.out);
        ran.err
    }

    fn user(&self, email: &str, admin: bool) -> i64 {
        let rows = self
            .app
            .store
            .query(
                "INSERT INTO users (issuer, subject, email, admin, created_at) \
                 VALUES ('https://id.test', $1, $1, $2, 1) RETURNING id",
                &vals![email, admin],
            )
            .unwrap();
        rows[0].int("id").unwrap()
    }

    fn device(&self, id: &str, name: &str, owner: i64) {
        let key = SecretKey::generate().public().to_string();
        let later = self.app.clock.now() + 3600;
        self.app
            .store
            .exec(
                "INSERT INTO devices (id, user_id, name, public_key, created_at, expires_at) \
                 VALUES ($1, $2, $3, $4, 1, $5)",
                &vals![id, owner, name, key, later],
            )
            .unwrap();
    }

    fn column(&self, sql: &str) -> Vec<String> {
        let rows = self.app.store.query(sql, &[]).unwrap();
        rows.iter()
            .map(|row| row.opt_text("v").unwrap().unwrap_or_default().to_string())
            .collect()
    }

    fn setting(&self, key: &str) -> Option<String> {
        settings::get(self.app.store.as_ref(), key).unwrap()
    }

    async fn post(&self, path: &str, body: Value) -> (StatusCode, String) {
        let request = Request::post(path)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        let response = router(self.app.clone()).oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, String::from_utf8(bytes.to_vec()).unwrap())
    }
}

#[test]
fn a_folder_without_a_database_is_refused_and_none_is_made() {
    let folder = tempfile::tempdir().unwrap();
    let ran = run_in(folder.path(), &["devices", "list"], "");
    assert!(!ran.ok);
    assert!(ran.err.contains("PRECI_DATA"), "{}", ran.err);
    assert!(!folder.path().join("preci.db").exists());
}

#[test]
fn devices_are_listed_revoked_and_restored() {
    let server = server();
    let ana = server.user("ana@acme.test", false);
    server.device("dev_laptop", "laptop\u{1b}[2J", ana);
    server.device("dev_other", "desk", ana);
    server
        .app
        .store
        .exec(
            "UPDATE devices SET suspended_at = 5, suspended_reason = 'disagreed' \
             WHERE id = 'dev_other'",
            &[],
        )
        .unwrap();

    let list = server.run(&["devices", "list"]);
    for part in [
        "dev_laptop",
        "dev_other",
        "ana@acme.test",
        "suspended: disagreed",
        // The other one is of the same person.
        "This person's device desk is suspended",
    ] {
        assert!(list.contains(part), "{part}: {list}");
    }
    // A name can't drive the admin's terminal.
    assert!(!list.contains('\u{1b}'), "{list:?}");

    // Either of them ends it for both.
    server.run(&["devices", "restore", "dev_laptop"]);
    assert!(!server.run(&["devices", "list"]).contains("suspended"));

    server.run(&["devices", "revoke", "dev_laptop"]);
    assert!(server.run(&["devices", "list"]).contains("revoked"));
    let error = server.refused(&["devices", "restore", "dev_laptop"], "");
    assert!(error.contains("revoked for good"), "{error}");
    let error = server.refused(&["devices", "revoke", "dev_nothing"], "");
    assert!(error.contains("preci-server admin devices list"), "{error}");
}

/// What the results of a device turned green is judged again, by the server that runs beside this.
#[test]
fn revoke_and_restore_queue_the_open_commits() {
    let server = server();
    let ana = server.user("ana@acme.test", false);
    server.device("dev_laptop", "laptop", ana);
    let store = &server.app.store;
    for sql in [
        "INSERT INTO heads (repo, sha, pr, first_seen_at, decision) \
         VALUES ('github.com/acme/web', 'abc', 1, 1, 'success')",
        "INSERT INTO attestations (repo, sha, device_id, nonce, bundle_version, compliance, \
         result, envelope, digest, received_at) VALUES ('github.com/acme/web', 'abc', \
         'dev_laptop', 'n', 1, 'compliant', 'PASSED', '{}', '', 1)",
        "UPDATE devices SET suspended_at = 5",
    ] {
        store.exec(sql, &[]).unwrap();
    }
    for action in ["restore", "revoke"] {
        store.exec("DELETE FROM jobs", &[]).unwrap();
        server.run(&["devices", action, "dev_laptop"]);
        let jobs = store.query("SELECT 1 AS one FROM jobs", &[]).unwrap();
        assert_eq!(jobs.len(), 1, "{action}");
    }
}

#[test]
fn signing_keys_are_added_listed_and_revoked() {
    let server = server();
    let key = SecretKey::generate().public().to_string();
    server.run(&["signing-keys", "add", &key]);
    assert!(server.run(&["signing-keys", "list"]).contains(&key));
    server.run(&["signing-keys", "revoke", &key]);
    assert!(server.run(&["signing-keys", "list"]).contains("revoked"));
    let error = server.refused(&["signing-keys", "add", &key], "");
    assert!(error.contains("revoked"), "{error}");
    server.refused(&["signing-keys", "add", "ed25519:nonsense"], "");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_build_host_is_enrolled_and_given_repos() {
    let server = server();
    // Someone has to own the host's login.
    let error = server.refused(&["hosts", "token"], "");
    assert!(error.contains("sign in"), "{error}");
    server.user("root@acme.test", true);
    server.user("ana@acme.test", false);
    server.refused(&["hosts", "token", "--as", "ana@acme.test"], "");

    let out = server.run(&["hosts", "token"]);
    let token = out.lines().next().unwrap().to_string();
    assert!(out.contains("--enroll-token"), "{out}");
    let key = SecretKey::generate().public().to_string();
    let body = json!({"token": token, "device_name": "builder", "public_key": key});
    let (status, answer) = server.post("/api/v1/login/enroll", body).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    let id = serde_json::from_str::<Value>(&answer).unwrap()["device_id"]
        .as_str()
        .unwrap()
        .to_string();

    assert!(server.run(&["hosts", "list"]).contains("no repos"));
    let repos = [
        "hosts", "assign", &id, "--repo", "acme/app", "--label", "gpu",
    ];
    server.run(&repos);
    let list = server.run(&["hosts", "list"]);
    for part in [id.as_str(), "builder", "github.com/acme/app", "gpu"] {
        assert!(list.contains(part), "{part}: {list}");
    }
    server.run(&["hosts", "assign", &id]);
    assert_eq!(
        server.column("SELECT repos AS v FROM hosts"),
        vec!["[]".to_string()]
    );

    let person = server.user("bob@acme.test", false);
    server.device("dev_person", "laptop", person);
    let error = server.refused(&["hosts", "assign", "dev_person", "--repo", "acme/app"], "");
    assert!(error.contains("person's device"), "{error}");
}

#[test]
fn a_scim_token_is_shown_once_and_only_its_hash_is_kept() {
    let server = server();
    let out = server.run(&["scim-token"]);
    let token = out.lines().next().unwrap();
    assert!(token.len() > 30, "{out}");
    let kept = server.setting("scim_token_hash").unwrap();
    assert!(!kept.contains(token));
}

#[test]
fn secrets_come_from_a_prompt_or_a_file_and_are_never_printed() {
    let server = server();
    let gitlab = StubGitlab::start();
    let url = gitlab.url();
    let token_file = server.folder.path().join("token");
    std::fs::write(&token_file, format!("{}\n", gitlab.token())).unwrap();
    let path = token_file.to_str().unwrap();

    let ran = run_in(
        server.folder.path(),
        &["gitlab", "--url", &url, "--token-file", path],
        &format!("{}\n", gitlab.signing_token()),
    );
    assert!(ran.ok, "{}", ran.err);
    for secret in [
        gitlab.token().to_string(),
        gitlab.signing_token().to_string(),
    ] {
        assert!(!ran.out.contains(&secret) && !ran.err.contains(&secret));
    }

    // There is no way to put a secret on the command line.
    let error = server.refused(&["gitlab", "--url", &url, "--token", "glpat-x"], "");
    assert!(error.contains("--token"), "{error}");
    assert!(!error.contains("glpat-x\n"), "{error}");

    server.with(&["bitbucket", "--workspace", "Acme"], "tok-1\nhook-1\n");
    assert_eq!(
        server.setting("bitbucket_workspace").as_deref(),
        Some("acme")
    );
    // Nothing typed is nothing saved.
    let error = server.refused(&["bitbucket", "--workspace", "other"], "");
    assert!(
        error.contains("empty") || error.contains("needs"),
        "{error}"
    );

    let error = server.refused(
        &["model-key", "anthropic", "--address", "http://10.0.0.1"],
        "sk-test-secret\n",
    );
    assert!(error.contains("address"), "{error}");
    assert!(!error.contains("sk-test-secret"), "{error}");
}

#[test]
fn the_sign_in_provider_is_refused_when_it_cannot_be_read() {
    let server = server();
    let ran = run_in(
        server.folder.path(),
        &[
            "sign-in",
            "--issuer",
            "http://127.0.0.1:1",
            "--client-id",
            "preci",
            "--admin-email",
            "root@acme.test",
        ],
        "very-secret\n",
    );
    assert!(!ran.ok);
    assert!(ran.err.contains("discovery"), "{}", ran.err);
    assert!(!ran.err.contains("very-secret"), "{}", ran.err);
    assert_eq!(server.setting("oidc"), None);
}
