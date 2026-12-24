//! The stubs must be as strict and as lenient as the real services, or later tests prove nothing.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use hmac::{Hmac, KeyInit, Mac};
use preci_stubs::{StubGithub, StubOidc, TokenFault};
use serde_json::{Value, json};

struct Fixture {
    _dir: tempfile::TempDir,
    bare: PathBuf,
    work: PathBuf,
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@example.test"])
        .args(["-c", "commit.gpgsign=false", "-c", "core.autocrlf=false"])
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

const WORKFLOW: &str = "on:\n  push:\n    branches: [main]\n  workflow_dispatch:\n    inputs:\n      preci_legs: { type: string, default: '' }\njobs:\n  test:\n    runs-on: ubuntu-latest\n    steps: []\n";

/// A bare repo with `main` and a branch `feature` one commit ahead.
fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let bare = dir.path().join("bare.git");
    let work = dir.path().join("work");
    std::fs::create_dir_all(&bare).unwrap();
    git(&bare, &["init", "--bare", "-b", "main"]);
    std::fs::create_dir_all(work.join(".github/workflows")).unwrap();
    git(&work, &["init", "-b", "main"]);
    std::fs::write(work.join(".github/workflows/ci.yml"), WORKFLOW).unwrap();
    std::fs::write(work.join("a.txt"), "one\n").unwrap();
    git(&work, &["add", "-A"]);
    git(&work, &["commit", "-m", "base"]);
    git(&work, &["remote", "add", "origin", bare.to_str().unwrap()]);
    git(&work, &["push", "origin", "main"]);
    git(&work, &["checkout", "-b", "feature"]);
    push_commit(&work, "two");
    Fixture {
        _dir: dir,
        bare,
        work,
    }
}

fn push_commit(work: &Path, text: &str) -> String {
    std::fs::write(work.join("a.txt"), format!("{text}\n")).unwrap();
    git(work, &["commit", "-am", text]);
    git(work, &["push", "origin", "feature"]);
    git(work, &["rev-parse", "HEAD"])
}

struct Reply {
    status: u16,
    body: Value,
    link: Option<String>,
}

fn call(method: &str, url: &str, token: Option<&str>, body: Option<Value>) -> Reply {
    call_with(method, url, token, body, &[("X-GitHub-Api-Version", API)])
}

const API: &str = "2026-03-10";

fn call_with(
    method: &str,
    url: &str,
    token: Option<&str>,
    body: Option<Value>,
    extra: &[(&str, &str)],
) -> Reply {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .max_redirects(0)
        .max_redirects_will_error(false)
        .build()
        .into();
    let auth = token.map(|t| format!("Bearer {t}"));
    macro_rules! headers {
        ($r:expr) => {{
            let mut r = $r.header("User-Agent", "preci-test");
            for (name, value) in extra {
                r = r.header(*name, *value);
            }
            match &auth {
                Some(a) => r.header("Authorization", a),
                None => r,
            }
        }};
    }
    let mut res = match method {
        "GET" => headers!(agent.get(url)).call(),
        "POST" => match body {
            Some(b) => headers!(agent.post(url)).send_json(b),
            None => headers!(agent.post(url)).send_empty(),
        },
        "PATCH" => headers!(agent.patch(url)).send_json(body.unwrap()),
        other => panic!("method {other}"),
    }
    .unwrap();
    let header = |n: &str| {
        res.headers()
            .get(n)
            .map(|v| v.to_str().unwrap().to_string())
    };
    let link = header("link").or_else(|| header("location"));
    let status = res.status().as_u16();
    let text = res.body_mut().read_to_string().unwrap();
    Reply {
        status,
        body: serde_json::from_str(&text).unwrap_or(Value::String(text)),
        link,
    }
}

fn app_jwt(gh: &StubGithub) -> String {
    let now = gh.now();
    jsonwebtoken::encode(
        &jsonwebtoken::Header::new(jsonwebtoken::Algorithm::RS256),
        &json!({"iat": now - 60, "exp": now + 540, "iss": gh.client_id()}),
        &jsonwebtoken::EncodingKey::from_rsa_pem(gh.private_key_pem().as_bytes()).unwrap(),
    )
    .unwrap()
}

fn installation_token(gh: &StubGithub, repo: &str) -> String {
    let url = format!(
        "{}/app/installations/{}/access_tokens",
        gh.url(),
        gh.installation_id()
    );
    let r = call(
        "POST",
        &url,
        Some(&app_jwt(gh)),
        Some(json!({"repositories": [repo]})),
    );
    assert_eq!(r.status, 201, "{}", r.body);
    r.body["token"].as_str().unwrap().to_string()
}

/// Post a completed check run as the App.
fn app_check(gh: &StubGithub, token: &str, sha: &str, name: &str, conclusion: &str) -> Reply {
    call(
        "POST",
        &format!("{}/repos/acme/app/check-runs", gh.url()),
        Some(token),
        Some(
            json!({"name": name, "head_sha": sha, "conclusion": conclusion,
                    "output": {"title": "t", "summary": "s"}}),
        ),
    )
}

fn setup() -> (Fixture, StubGithub, u64, String) {
    let fx = fixture();
    let gh = StubGithub::start();
    gh.add_repo("acme/app", &fx.bare);
    let pr = gh.open_pr("acme/app", "feature", "dev", false);
    gh.require_check("acme/app", "preci/verified", gh.app_id());
    let head = git(&fx.work, &["rev-parse", "HEAD"]);
    (fx, gh, pr, head)
}

#[test]
fn neutral_and_skipped_satisfy_like_github() {
    let (_fx, gh, pr, head) = setup();
    let token = installation_token(&gh, "app");
    assert!(gh.mergeable("acme/app", pr).is_err());
    for (conclusion, passes) in [
        ("failure", false),
        ("neutral", true),
        ("action_required", false),
        ("skipped", true),
        ("cancelled", false),
        ("timed_out", false),
        ("success", true),
    ] {
        assert_eq!(
            app_check(&gh, &token, &head, "preci/verified", conclusion).status,
            201
        );
        let got = gh.mergeable("acme/app", pr);
        assert_eq!(got.is_ok(), passes, "{conclusion}: {got:?}");
    }
    assert_eq!(gh.check_runs("acme/app", &head).len(), 7);
}

#[test]
fn other_app_does_not_satisfy() {
    let (_fx, gh, pr, head) = setup();
    gh.post_check_run("acme/app", &head, "preci/verified", "success", 999);
    let err = gh.mergeable("acme/app", pr).unwrap_err();
    assert!(err.contains("preci/verified"), "{err}");
    let token = installation_token(&gh, "app");
    app_check(&gh, &token, &head, "preci/verified", "success");
    // A later run from another App doesn't take the pinned App's place.
    gh.post_check_run("acme/app", &head, "preci/verified", "failure", 999);
    gh.mergeable("acme/app", pr).unwrap();
}

#[test]
fn old_sha_does_not_satisfy_after_push() {
    let (fx, gh, pr, head) = setup();
    let token = installation_token(&gh, "app");
    app_check(&gh, &token, &head, "preci/verified", "success");
    gh.mergeable("acme/app", pr).unwrap();
    let new_head = push_commit(&fx.work, "three");
    assert!(gh.mergeable("acme/app", pr).is_err());
    assert!(gh.merge("acme/app", pr).is_err());
    app_check(&gh, &token, &new_head, "preci/verified", "success");
    let merged = gh.merge("acme/app", pr).unwrap();
    assert_eq!(git(&fx.bare, &["rev-parse", "main"]), merged);
    assert_eq!(git(&fx.bare, &["show", "main:a.txt"]), "three");
}

#[test]
fn check_run_needs_installation_token() {
    let (_fx, gh, _pr, head) = setup();
    let jwt = app_jwt(&gh);
    assert_eq!(
        app_check(&gh, &jwt, &head, "preci/verified", "success").status,
        403
    );
    assert_eq!(
        app_check(&gh, gh.user_token(), &head, "preci/verified", "success").status,
        403
    );
    assert_eq!(
        app_check(&gh, "nonsense", &head, "preci/verified", "success").status,
        401
    );
    assert!(gh.check_runs("acme/app", &head).is_empty());

    let token = installation_token(&gh, "app");
    let made = app_check(&gh, &token, &head, "preci/verified", "success");
    assert_eq!(made.status, 201);
    assert_eq!(made.body["app"]["id"], json!(gh.app_id()));
    let patched = call(
        "PATCH",
        &format!("{}/repos/acme/app/check-runs/{}", gh.url(), made.body["id"]),
        Some(&token),
        Some(json!({"conclusion": "failure"})),
    );
    assert_eq!(patched.status, 200);
    assert_eq!(
        gh.check_runs("acme/app", &head)[0].conclusion.as_deref(),
        Some("failure")
    );

    // The token was narrowed to one repo and dies after an hour.
    let fx2 = fixture();
    gh.add_repo("acme/other", &fx2.bare);
    let other = format!("{}/repos/acme/other", gh.url());
    assert_eq!(call("GET", &other, Some(&token), None).status, 404);
    gh.set_time(gh.now() + 3601);
    let app = format!("{}/repos/acme/app", gh.url());
    assert_eq!(call("GET", &app, Some(&token), None).status, 401);
}

#[test]
fn an_advanced_clock_runs_on() {
    let (_fx, gh, _pr, _head) = setup();
    let app = format!("{}/repos/acme/app", gh.url());
    let token = installation_token(&gh, "app");
    let before = gh.now();
    gh.advance(3000);
    assert_eq!(call("GET", &app, Some(&token), None).status, 200);
    gh.advance(601);
    assert!((before + 3601..before + 3661).contains(&gh.now()));
    assert_eq!(call("GET", &app, Some(&token), None).status, 401);
    // A new token is good for an hour from the moved time.
    let token = installation_token(&gh, "app");
    assert_eq!(call("GET", &app, Some(&token), None).status, 200);
}

#[test]
fn dispatch_rejects_sha_as_ref() {
    let (_fx, gh, _pr, head) = setup();
    let token = installation_token(&gh, "app");
    let url = format!(
        "{}/repos/acme/app/actions/workflows/ci.yml/dispatches",
        gh.url()
    );
    let dispatch = |body: Value| call("POST", &url, Some(&token), Some(body));
    assert_eq!(dispatch(json!({"ref": head})).status, 422);
    assert_eq!(
        dispatch(json!({"ref": "feature", "inputs": {"nope": "1"}})).status,
        422
    );
    assert!(gh.dispatched("acme/app").is_empty());

    let ok = dispatch(json!({"ref": "feature", "inputs": {"preci_legs": "{}"}}));
    assert_eq!(ok.status, 200, "{}", ok.body);
    let runs = gh.dispatched("acme/app");
    assert_eq!(runs.len(), 1);
    assert_eq!(ok.body["workflow_run_id"], json!(runs[0].id));
    assert_eq!(runs[0].workflow, "ci.yml");
    assert_eq!(runs[0].r#ref, "feature");
    assert_eq!(runs[0].head_sha, head);
    assert_eq!(runs[0].inputs["preci_legs"], "{}");
    // A person starting the same workflow is not a dispatch by the App.
    gh.start_run("acme/app", "ci.yml", "feature", "dev", "workflow_dispatch");
    assert_eq!(gh.dispatched("acme/app").len(), 1);
}

/// One-request-at-a-time webhook receiver that answers 202.
/// Headers and raw body of one received webhook.
type Hook = (Vec<(String, String)>, Vec<u8>);

fn receiver() -> (String, mpsc::Receiver<Hook>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/webhooks/github", listener.local_addr().unwrap());
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut reader = BufReader::new(stream.unwrap());
            let mut headers = Vec::new();
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            loop {
                line.clear();
                reader.read_line(&mut line).unwrap();
                let Some((name, value)) = line.trim_end().split_once(':') else {
                    break;
                };
                headers.push((name.to_ascii_lowercase(), value.trim().to_string()));
            }
            let len = headers
                .iter()
                .find(|(n, _)| n == "content-length")
                .map_or(0, |(_, v)| v.parse().unwrap());
            let mut body = vec![0; len];
            reader.read_exact(&mut body).unwrap();
            reader
                .get_mut()
                .write_all(
                    b"HTTP/1.1 202 Accepted\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
                )
                .unwrap();
            if tx.send((headers, body)).is_err() {
                return;
            }
        }
    });
    (url, rx)
}

#[test]
fn webhook_is_signed_and_has_delivery_id() {
    let fx = fixture();
    let gh = StubGithub::start();
    gh.add_repo("acme/app", &fx.bare);
    let (url, rx) = receiver();
    gh.webhook_target(&url, "s3cret");
    let pr = gh.open_pr("acme/app", "feature", "dev", false);
    gh.label("acme/app", pr, "owner", "preci-override");

    let mut ids = Vec::new();
    for action in ["opened", "labeled"] {
        let (headers, body) = rx.recv().unwrap();
        let header = |n: &str| {
            headers
                .iter()
                .find(|(k, _)| k == n)
                .map(|(_, v)| v.clone())
                .unwrap_or_else(|| panic!("no {n} header"))
        };
        let mut mac = Hmac::<sha2::Sha256>::new_from_slice(b"s3cret").unwrap();
        mac.update(&body);
        assert_eq!(
            header("x-hub-signature-256"),
            format!("sha256={}", hex::encode(mac.finalize().into_bytes()))
        );
        assert_eq!(header("x-github-event"), "pull_request");
        ids.push(header("x-github-delivery"));
        let payload: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(payload["action"], action);
        assert_eq!(payload["number"], json!(pr));
        assert_eq!(payload["repository"]["full_name"], "acme/app");
        if action == "labeled" {
            assert_eq!(payload["sender"]["login"], "owner");
            assert_eq!(payload["label"]["name"], "preci-override");
        }
    }
    assert_ne!(ids[0], ids[1]);
    gh.redeliver(&ids[0]);
    let (headers, _) = rx.recv().unwrap();
    assert!(headers.iter().any(|(_, v)| *v == ids[0]));
    assert!(gh.deliveries().iter().all(|d| d.status == 202));
}

#[test]
fn contents_merge_base_and_pages_read_from_the_bare_repo() {
    let (fx, gh, _pr, head) = setup();
    let token = installation_token(&gh, "app");
    let repo = format!("{}/repos/acme/app", gh.url());
    let get = |path: &str| call("GET", &format!("{repo}{path}"), Some(&token), None);

    let base = git(&fx.work, &["rev-parse", "main"]);
    assert_eq!(get("/branches/main").body["commit"]["sha"], base.as_str());
    let compare = get(&format!("/compare/main...{head}"));
    assert_eq!(compare.body["merge_base_commit"]["sha"], base.as_str());
    assert_eq!(compare.body["files"][0]["filename"], "a.txt");
    let file = get(&format!("/contents/a.txt?ref={head}")).body;
    let content = file["content"].as_str().unwrap();
    assert!(content.ends_with('\n'), "GitHub wraps base64 in lines");
    assert_eq!(STANDARD.decode(content.trim()).unwrap(), b"two\n");
    assert_eq!(get("/contents/missing").status, 404);
    let tree = git(&fx.work, &["rev-parse", &format!("{head}^{{tree}}")]);
    assert_eq!(
        get(&format!("/git/commits/{head}")).body["tree"]["sha"],
        tree.as_str()
    );
    assert_eq!(get(&format!("/commits/{head}/pulls")).body[0]["number"], 1);

    let id = gh.start_run("acme/app", "ci.yml", "feature", "dev", "pull_request");
    let jobs: Vec<String> = (0..130).map(|i| format!("job {i}")).collect();
    let jobs: Vec<(&str, &str, u32)> = jobs.iter().map(|n| (n.as_str(), "success", 61)).collect();
    gh.finish_run(id, &jobs);
    let page = get(&format!("/actions/runs/{id}/jobs?per_page=100"));
    assert_eq!(page.body["total_count"], 130);
    assert_eq!(page.body["jobs"].as_array().unwrap().len(), 100);
    let next = page.link.unwrap();
    assert!(
        next.contains("page=2") && next.contains("rel=\"next\""),
        "{next}"
    );
    let rest = get(&format!("/actions/runs/{id}/jobs?per_page=100&page=2"));
    assert_eq!(rest.body["jobs"].as_array().unwrap().len(), 30);

    let rules = get("/rules/branches/main").body;
    assert_eq!(
        rules[0]["parameters"]["required_status_checks"][0],
        json!({"context": "preci/verified", "integration_id": gh.app_id()})
    );
}

#[test]
fn unknown_paths_and_injected_failures_are_loud() {
    let fx = fixture();
    let gh = StubGithub::start();
    gh.add_repo("acme/app", &fx.bare);
    let url = format!("{}/repos/acme/app/nope", gh.url());
    assert_eq!(call("GET", &url, Some(gh.user_token()), None).status, 501);
    assert_eq!(gh.unknown_requests(), ["GET /repos/acme/app/nope"]);
    gh.fail_next("/user", 429);
    let user = format!("{}/user", gh.url());
    assert_eq!(call("GET", &user, Some(gh.user_token()), None).status, 429);
    assert_eq!(call("GET", &user, Some(gh.user_token()), None).status, 200);
}

#[test]
fn manifest_flow_hands_out_credentials_once() {
    let gh = StubGithub::start();
    let manifest = json!({"url": "http://127.0.0.1:9",
                          "redirect_url": "http://127.0.0.1:9/setup/github-app/callback",
                          "default_permissions": {"checks": "write"}});
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .max_redirects(0)
        .max_redirects_will_error(false)
        .build()
        .into();
    let res = agent
        .post(&format!("{}/settings/apps/new?state=abc", gh.url()))
        .send_form([("manifest", manifest.to_string().as_str())])
        .unwrap();
    assert_eq!(res.status().as_u16(), 302);
    let location = res.headers().get("location").unwrap().to_str().unwrap();
    assert!(location.ends_with("&state=abc"), "{location}");
    let code = location
        .split("code=")
        .nth(1)
        .unwrap()
        .split('&')
        .next()
        .unwrap();
    let url = format!("{}/app-manifests/{code}/conversions", gh.url());
    let first = call("POST", &url, None, None);
    assert_eq!(first.status, 201);
    assert_eq!(first.body["id"], json!(gh.app_id()));
    assert_eq!(first.body["pem"], gh.private_key_pem());
    assert_eq!(first.body["webhook_secret"], gh.webhook_secret());
    assert_eq!(call("POST", &url, None, None).status, 404);
}

/// Drive the code flow and return the token response.
fn oidc_login(idp: &StubOidc) -> Value {
    let redirect = "http%3A%2F%2F127.0.0.1%3A9%2Fauth%2Fcallback";
    let auth = call(
        "GET",
        &format!(
            "{}/authorize?response_type=code&client_id={}&redirect_uri={redirect}&scope=openid+email&state=st&nonce=n1\
             &code_challenge=E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM&code_challenge_method=S256",
            idp.issuer(),
            idp.client_id()
        ),
        None,
        None,
    );
    assert_eq!(auth.status, 302, "{}", auth.body);
    let location = auth.link.unwrap();
    assert!(location.contains("state=st"), "{location}");
    let code = location
        .split("code=")
        .nth(1)
        .unwrap()
        .split('&')
        .next()
        .unwrap();
    let form = [
        ("grant_type", "authorization_code"),
        ("code", code),
        ("redirect_uri", "http://127.0.0.1:9/auth/callback"),
        // RFC 7636, appendix B.
        (
            "code_verifier",
            "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk",
        ),
        ("client_id", idp.client_id()),
        ("client_secret", idp.client_secret()),
    ];
    let url = format!("{}/token", idp.issuer());
    let mut res = ureq::post(&url).send_form(form).unwrap();
    let body: Value = serde_json::from_str(&res.body_mut().read_to_string().unwrap()).unwrap();
    assert!(ureq::post(&url).send_form(form).is_err(), "code used twice");
    body
}

#[test]
fn oidc_issues_signed_tokens_and_injects_faults() {
    let idp = StubOidc::start();
    let discovery = call(
        "GET",
        &format!("{}/.well-known/openid-configuration", idp.issuer()),
        None,
        None,
    )
    .body;
    assert_eq!(discovery["issuer"], idp.issuer().as_str());
    let jwks = call("GET", discovery["jwks_uri"].as_str().unwrap(), None, None).body;
    let key = jsonwebtoken::DecodingKey::from_rsa_components(
        jwks["keys"][0]["n"].as_str().unwrap(),
        jwks["keys"][0]["e"].as_str().unwrap(),
    )
    .unwrap();
    let verify = |token: &str| {
        let mut v = jsonwebtoken::Validation::new(jsonwebtoken::Algorithm::RS256);
        v.set_audience(&[idp.client_id()]);
        v.set_issuer(&[idp.issuer()]);
        v.leeway = 0;
        jsonwebtoken::decode::<Value>(token, &key, &v).map(|d| d.claims)
    };

    idp.sign_in_as("admin@acme.test");
    let body = oidc_login(&idp);
    let claims = verify(body["id_token"].as_str().unwrap()).unwrap();
    assert_eq!(claims["email"], "admin@acme.test");
    assert_eq!(claims["email_verified"], true);
    assert_eq!(claims["nonce"], "n1");

    idp.email_verified(false);
    let body = oidc_login(&idp);
    let claims = verify(body["id_token"].as_str().unwrap()).unwrap();
    assert_eq!(claims["email_verified"], false);

    for fault in [
        TokenFault::WrongNonce,
        TokenFault::WrongAudience,
        TokenFault::Expired,
        TokenFault::BadSignature,
    ] {
        idp.next_token(fault);
        let body = oidc_login(&idp);
        let token = body["id_token"].as_str().unwrap();
        match fault {
            TokenFault::WrongNonce => assert_ne!(verify(token).unwrap()["nonce"], "n1"),
            _ => assert!(verify(token).is_err(), "{fault:?}"),
        }
        // Only the next token is faulty.
        let body = oidc_login(&idp);
        assert!(verify(body["id_token"].as_str().unwrap()).is_ok());
    }
}

#[test]
fn stub_gh_opens_a_pr_and_refuses_other_commands() {
    let fx = fixture();
    let gh = StubGithub::start();
    gh.add_repo("acme/app", &fx.bare);
    let run = |args: &[&str], stub: Option<String>| {
        let mut cmd = Command::new(preci_stubs::gh_path());
        cmd.args(args)
            .current_dir(&fx.work)
            .env_remove("PRECI_STUB_GITHUB");
        if let Some(url) = stub {
            cmd.env("PRECI_STUB_GITHUB", url);
        }
        let out = cmd.output().unwrap();
        (
            out.status.code().unwrap(),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    };
    assert_eq!(run(&["auth", "status"], Some(gh.url())).0, 0);
    let (code, _, err) = run(&["auth", "status"], None);
    assert_eq!(code, 1);
    assert!(err.contains("gh auth login"), "{err}");

    let args = [
        "pr", "create", "--title", "T", "--body", "B", "--base", "main",
    ];
    let (code, out, err) = run(&args, Some(gh.url()));
    assert_eq!(code, 0, "{err}");
    assert!(out.trim().ends_with("/acme/app/pull/1"), "{out}");
    gh.mergeable("acme/app", 1).unwrap();

    let (code, _, err) = run(&["secret", "set", "X"], Some(gh.url()));
    assert_eq!(code, 1);
    assert!(err.contains("gh secret set X"), "{err}");
}

#[test]
fn a_token_can_do_only_what_the_app_was_granted() {
    let (_fx, gh, _pr, head) = setup();
    let post = |token: &str| app_check(&gh, token, &head, "x", "success").status;
    assert_eq!(post(&installation_token(&gh, "app")), 201);
    gh.set_app_permission("checks", Some("read"));
    assert_eq!(post(&installation_token(&gh, "app")), 403);

    let url = format!(
        "{}/app/installations/{}/access_tokens",
        gh.url(),
        gh.installation_id()
    );
    let ask = |permissions: Value| {
        let body = json!({"repositories": ["app"], "permissions": permissions});
        call("POST", &url, Some(&app_jwt(&gh)), Some(body))
    };
    assert_eq!(ask(json!({"checks": "write"})).status, 422);
    let narrow = ask(json!({"metadata": "read"}));
    assert_eq!(narrow.body["permissions"], json!({"metadata": "read"}));
    let token = narrow.body["token"].as_str().unwrap();
    let pulls = format!("{}/repos/acme/app/pulls", gh.url());
    assert_eq!(call("GET", &pulls, Some(token), None).status, 403);
}

#[test]
fn dispatch_answers_with_the_run_only_in_the_current_api_version() {
    let (_fx, gh, _pr, _head) = setup();
    let token = installation_token(&gh, "app");
    let url = format!(
        "{}/repos/acme/app/actions/workflows/ci.yml/dispatches",
        gh.url()
    );
    let dispatch = |headers: &[(&str, &str)]| {
        let body = json!({"ref": "feature"});
        call_with("POST", &url, Some(&token), Some(body), headers).status
    };
    assert_eq!(dispatch(&[]), 204);
    assert_eq!(dispatch(&[("X-GitHub-Api-Version", API)]), 200);
    assert_eq!(dispatch(&[("X-GitHub-Api-Version", "2020-01-01")]), 400);
}

#[test]
fn large_files_come_without_their_content() {
    let (fx, gh, _pr, _head) = setup();
    let token = installation_token(&gh, "app");
    std::fs::write(fx.work.join("big.txt"), "x".repeat(1024 * 1024 + 1)).unwrap();
    git(&fx.work, &["add", "big.txt"]);
    let head = push_commit(&fx.work, "big");
    let get = |accept: &str| {
        let url = format!("{}/repos/acme/app/contents/big.txt?ref={head}", gh.url());
        call_with("GET", &url, Some(&token), None, &[("Accept", accept)])
    };
    assert_eq!(get("application/vnd.github+json").status, 403);
    let object = get("application/vnd.github.object+json").body;
    assert_eq!(object["encoding"], "none");
    assert_eq!(object["content"], "");
    let raw = get("application/vnd.github.raw+json").body;
    assert_eq!(raw.as_str().unwrap().len(), 1024 * 1024 + 1);
}
