//! Login, sessions and policy bundles, against a stand-in server.

mod support;

use std::cell::RefCell;
use std::io::{Read, Write};
use std::path::Path;
use std::time::{Duration, Instant};

use preci_attest::keys::{PublicKey, SecretKey};
use preci_attest::statement::{CONFIG_FORMAT, Platform, RunPredicate, RunResult, open_run};
use preci_client::bundle::{BundleState, Current, bundle_in};
use preci_client::http::{same_server, server_url};
use preci_client::llm::LlmRunRequest;
use preci_client::login::{LOGIN_TIMEOUT, LoginHow, Screen, login_in};
use preci_client::{Client, ClientError};
use preci_core::config::{Budget, OrgRef, Os};
use preci_core::repo_name::RepoName;
use preci_core::report::Compliance;
use support::{DEVICE_ID, Fake, bundle, bundle_for, bundle_until, now};
use tempfile::TempDir;

const ORG: &[(&str, &str)] = &[("org.yml", "name: acme\n")];

struct Setup {
    fake: Fake,
    state: TempDir,
    signer: SecretKey,
}

impl Setup {
    fn new() -> Setup {
        Setup {
            fake: Fake::start(),
            state: tempfile::tempdir().unwrap(),
            signer: SecretKey::generate(),
        }
    }

    fn logged_in() -> Setup {
        let s = Setup::new();
        s.enroll();
        s
    }

    fn enroll(&self) {
        self.fake.with(|d| d.enroll_token = Some("once".into()));
        let how = LoginHow::EnrollToken("once".into());
        login_in(self.state.path(), &self.fake.url, how, &quiet()).unwrap();
        self.fake.with(|d| d.requests.clear());
    }

    fn org(&self) -> OrgRef {
        self.org_with(&[&self.signer])
    }

    fn org_with(&self, keys: &[&SecretKey]) -> OrgRef {
        OrgRef {
            server: self.fake.url.clone(),
            bundle_keys: keys.iter().map(|k| k.public().to_string()).collect(),
        }
    }

    fn current(&self) -> Current {
        bundle_in(self.state.path(), &self.org(), true)
    }

    fn client(&self) -> Result<Client, ClientError> {
        Client::for_server_in(self.state.path(), &self.fake.url)
    }
}

fn quiet() -> Screen<'static> {
    Screen {
        say: &|_| {},
        open: &|_| false,
        wait: Duration::from_secs(10),
    }
}

fn fresh(c: &Current) -> u64 {
    match &c.state {
        BundleState::Fresh(b) => b.version,
        other => panic!("expected a fresh bundle, got {other:?} {:?}", c.notes),
    }
}

fn cached(c: &Current) -> u64 {
    match &c.state {
        BundleState::Cached(b) => b.version,
        other => panic!("expected the saved bundle, got {other:?} {:?}", c.notes),
    }
}

fn get(url: &str) -> String {
    let url = url::Url::parse(url).unwrap();
    let addr = (url.host_str().unwrap(), url.port().unwrap());
    let mut stream = std::net::TcpStream::connect(addr).unwrap();
    let query = url.query().map_or(String::new(), |q| format!("?{q}"));
    write!(
        stream,
        "GET {}{query} HTTP/1.1\r\nHost: x\r\n\r\n",
        url.path()
    )
    .unwrap();
    let mut answer = String::new();
    let _ = stream.read_to_string(&mut answer);
    answer
}

fn param(url: &str, name: &str) -> String {
    let url = url::Url::parse(url).unwrap();
    let found = url.query_pairs().find(|(k, _)| k == name);
    found.unwrap().1.into_owned()
}

// ---- login ----------------------------------------------------------------------------------

#[test]
fn browser_login_enrolls_this_computer() {
    let s = Setup::new();
    let data = s.fake.data.clone();
    let open = move |url: &str| {
        {
            let mut d = data.lock().unwrap();
            d.code_challenge = Some(param(url, "code_challenge"));
            d.device_key = Some(param(url, "public_key"));
        }
        assert_eq!(param(url, "code_challenge_method"), "S256");
        let back = param(url, "redirect_uri");
        assert!(back.starts_with("http://127.0.0.1:"), "{back}");
        let state = param(url, "state");
        std::thread::spawn(move || {
            // Browsers ask for this on their own; it must not end the wait.
            get(&back.replace("/callback", "/favicon.ico"));
            get(&format!("{back}?code=the-code&state={state}"));
        });
        true
    };
    let screen = Screen {
        open: &open,
        ..quiet()
    };
    let device = login_in(s.state.path(), &s.fake.url, LoginHow::Browser, &screen).unwrap();
    assert_eq!(device.device_id, DEVICE_ID);
    // The saved key is the one that was enrolled: a session works.
    let name = RepoName::parse("acme/app").unwrap();
    let nonce = s.client().unwrap().nonce(&name, &"a".repeat(40)).unwrap();
    assert_eq!((nonce.nonce.as_str(), nonce.bundle_version), ("nonce-1", 7));
}

#[test]
fn login_state_mismatch_rejected() {
    let s = Setup::new();
    let open = |url: &str| {
        let back = param(url, "redirect_uri");
        std::thread::spawn(move || get(&format!("{back}?code=the-code&state=guessed")));
        true
    };
    let screen = Screen {
        open: &open,
        wait: Duration::from_secs(1),
        ..quiet()
    };
    let e = login_in(s.state.path(), &s.fake.url, LoginHow::Browser, &screen).unwrap_err();
    assert!(e.to_string().contains("preci login"), "{e:#}");
    assert!(
        !s.fake.requests().iter().any(|r| r.contains("login/token")),
        "the code must not be used"
    );
    assert!(matches!(s.client(), Err(ClientError::NotLoggedIn)));
}

/// Any page in the browser can send such a request.
#[test]
fn a_wrong_state_does_not_end_the_login() {
    let s = Setup::new();
    let data = s.fake.data.clone();
    let open = move |url: &str| {
        {
            let mut d = data.lock().unwrap();
            d.code_challenge = Some(param(url, "code_challenge"));
            d.device_key = Some(param(url, "public_key"));
        }
        let (back, state) = (param(url, "redirect_uri"), param(url, "state"));
        std::thread::spawn(move || {
            let said = get(&format!("{back}?code=other&state=guessed"));
            assert!(said.contains("400"), "{said}");
            get(&format!("{back}?error=access_denied"));
            get(&format!("{back}?code=the-code&state={state}"));
        });
        true
    };
    let screen = Screen {
        open: &open,
        ..quiet()
    };
    let device = login_in(s.state.path(), &s.fake.url, LoginHow::Browser, &screen).unwrap();
    assert_eq!(device.device_id, DEVICE_ID);
}

/// A new key with the old device id would sign results that the server refuses.
#[test]
fn a_login_that_cannot_save_the_device_keeps_the_old_key() {
    let s = Setup::logged_in();
    let device = only_file(&s.state.path().join("devices"), "json");
    let key = only_file(&s.state.path().join("devices"), "key");
    let old_key = std::fs::read(&key).unwrap();
    // The device file can't be written: its name is taken by a folder that is not empty.
    std::fs::remove_file(&device).unwrap();
    std::fs::create_dir(&device).unwrap();
    std::fs::write(device.join("x"), "").unwrap();
    s.fake.with(|d| d.enroll_token = Some("again".into()));
    let how = LoginHow::EnrollToken("again".into());
    login_in(s.state.path(), &s.fake.url, how, &quiet()).unwrap_err();
    assert_eq!(std::fs::read(&key).unwrap(), old_key);
}

#[test]
fn login_times_out_after_5_min() {
    assert_eq!(LOGIN_TIMEOUT, Duration::from_secs(300));
    let s = Setup::new();
    let screen = Screen {
        open: &|_| true,
        wait: Duration::from_millis(200),
        ..quiet()
    };
    let started = Instant::now();
    let e = login_in(s.state.path(), &s.fake.url, LoginHow::Browser, &screen).unwrap_err();
    assert!(started.elapsed() < Duration::from_secs(5));
    assert!(e.to_string().ends_with("`preci login`."), "{e:#}");
    assert!(matches!(s.client(), Err(ClientError::NotLoggedIn)));
}

#[test]
fn login_shows_key_fingerprints() {
    let s = Setup::new();
    let said = RefCell::new(String::new());
    let say = |line: &str| said.borrow_mut().push_str(line);
    let screen = Screen {
        say: &say,
        ..quiet()
    };
    // No browser here, so this is the device-code flow.
    let device = login_in(s.state.path(), &s.fake.url, LoginHow::Browser, &screen).unwrap();
    let said = said.borrow();
    assert!(said.contains(&device.fingerprint), "{said}");
    assert!(said.contains("WDJB-MJHT"), "{said}");
    assert!(
        said.contains("https://preci.acme.test/login/device"),
        "{said}"
    );
    assert!(!said.contains("secret-device-code"), "{said}");
}

#[test]
fn device_code_login_waits_and_stops_when_refused() {
    let s = Setup::new();
    s.fake
        .with(|d| d.polls = ["authorization_pending".to_string()].into());
    login_in(s.state.path(), &s.fake.url, LoginHow::DeviceCode, &quiet()).unwrap();

    for error in ["access_denied", "expired_token"] {
        let s = Setup::new();
        s.fake.with(|d| d.polls = [error.to_string()].into());
        let how = LoginHow::DeviceCode;
        let e = login_in(s.state.path(), &s.fake.url, how, &quiet()).unwrap_err();
        assert!(e.to_string().contains("preci login"), "{error}: {e:#}");
        assert!(matches!(s.client(), Err(ClientError::NotLoggedIn)));
    }
}

#[test]
fn a_failed_login_keeps_the_old_one() {
    let s = Setup::logged_in();
    let how = LoginHow::EnrollToken("wrong".into());
    login_in(s.state.path(), &s.fake.url, how, &quiet()).unwrap_err();
    s.fake.publish(bundle(7, ORG, &s.signer));
    assert_eq!(fresh(&s.current()), 7);
}

#[test]
fn http_server_url_refused_unless_loopback() {
    for bad in [
        "http://preci.acme.test",
        "http://127.0.0.1.evil.test",
        "http://localhost.evil.test:80",
        "http://10.0.0.1",
        "ftp://preci.acme.test",
        "https://user:pass@preci.acme.test",
        "preci.acme.test",
    ] {
        assert!(server_url(bad).is_err(), "{bad}");
    }
    for good in [
        "https://preci.acme.test",
        "http://127.0.0.1:8787",
        "http://localhost:8787",
        "http://[::1]:8787",
    ] {
        assert_eq!(server_url(good).unwrap(), good);
        assert_eq!(server_url(&format!("{good}/")).unwrap(), good);
    }
    let state = tempfile::tempdir().unwrap();
    let e = login_in(
        state.path(),
        "http://preci.acme.test",
        LoginHow::DeviceCode,
        &quiet(),
    )
    .unwrap_err();
    assert!(e.to_string().contains("https://"), "{e:#}");
}

// ---- sessions -------------------------------------------------------------------------------

#[test]
fn token_is_renewed_when_expired() {
    let s = Setup::logged_in();
    let client = s.client().unwrap();
    let name = RepoName::parse("acme/app").unwrap();
    let sessions = || s.fake.with(|d| d.sessions);

    client.nonce(&name, "c").unwrap();
    client.nonce(&name, "c").unwrap();
    assert_eq!(sessions(), 1, "a token is used again");

    // The server no longer takes it.
    s.fake.with(|d| d.tokens.clear());
    client.nonce(&name, "c").unwrap();
    assert_eq!(sessions(), 2);

    // It says it is over.
    s.fake.with(|d| {
        d.tokens.clear();
        d.token_seconds = -1;
    });
    client.nonce(&name, "c").unwrap();
    client.nonce(&name, "c").unwrap();
    assert_eq!(sessions(), 4);

    // A server that never accepts a token is asked twice, not for ever.
    s.fake
        .with(|d| d.refuse = Some(("/api/v1/nonces".into(), 401, "bad_token".into())));
    assert!(matches!(
        client.nonce(&name, "c"),
        Err(ClientError::Refused(_))
    ));
    assert_eq!(sessions(), 6);
}

#[test]
fn token_never_in_errors() {
    let s = Setup::logged_in();
    let client = s.client().unwrap();
    let name = RepoName::parse("acme/app").unwrap();
    s.fake
        .with(|d| d.refuse = Some(("/api/v1/nonces".into(), 500, "broken".into())));
    let e = client.nonce(&name, "c").unwrap_err();
    // Not a refusal: it can work later.
    assert!(matches!(e, ClientError::Broken(_)), "{e:?}");
    let shown = format!("{e} {e:?} {client:?}");
    assert!(!shown.contains("secret-token"), "{shown}");
    assert!(!shown.contains("ed25519-secret"), "{shown}");
}

#[test]
fn a_gateway_error_counts_as_unreachable() {
    let s = Setup::logged_in();
    s.fake
        .with(|d| d.refuse = Some(("/api/v1/session".into(), 503, "down".into())));
    let name = RepoName::parse("acme/app").unwrap();
    let e = s.client().unwrap().nonce(&name, "c").unwrap_err();
    assert_eq!(e, ClientError::Unreachable);
}

#[test]
fn server_text_cannot_control_the_terminal() {
    let s = Setup::logged_in();
    let evil = "\u{1b}[2J\u{202e}oops".to_string();
    s.fake
        .with(|d| d.refuse = Some(("/api/v1/nonces".into(), 403, evil)));
    let name = RepoName::parse("acme/app").unwrap();
    let e = s.client().unwrap().nonce(&name, "c").unwrap_err();
    let shown = e.to_string();
    assert!(shown.contains("oops"), "{shown}");
    assert!(
        !shown.contains(['\u{1b}', '\u{202e}']),
        "{}",
        shown.escape_debug()
    );
}

// ---- bundles --------------------------------------------------------------------------------

#[test]
fn not_logged_in_asks_nothing_of_the_server() {
    let s = Setup::new();
    s.fake.publish(bundle(7, ORG, &s.signer));
    let c = s.current();
    match &c.state {
        BundleState::None(why) => assert!(why.contains("preci login"), "{why}"),
        other => panic!("{other:?}"),
    }
    assert!(s.fake.requests().is_empty());
}

#[test]
fn offline_uses_cached_bundle() {
    let mut s = Setup::logged_in();
    s.fake.publish(bundle(7, ORG, &s.signer));
    assert_eq!(fresh(&s.current()), 7);
    s.fake.stop();
    let c = s.current();
    assert_eq!(cached(&c), 7);
    assert!(!c.reached);
    assert!(c.notes.iter().any(|n| n.contains("reach")), "{:?}", c.notes);
}

#[test]
fn offline_without_cache_is_unknown() {
    let mut s = Setup::logged_in();
    s.fake.stop();
    let c = s.current();
    assert!(matches!(c.state, BundleState::None(_)), "{:?}", c.state);
}

#[test]
fn older_bundle_rejected() {
    let s = Setup::logged_in();
    s.fake.publish(bundle(7, ORG, &s.signer));
    s.current();
    s.fake.publish(bundle(6, ORG, &s.signer));
    let c = s.current();
    assert_eq!(cached(&c), 7);
    let note = c.notes.join("\n");
    assert!(
        note.contains("version 6") && note.contains("version 7"),
        "{note}"
    );

    // Without the saved bundle the highest version still counts.
    let file = only_file(&s.state.path().join("bundles"), "json");
    let mut saved: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    saved["envelope"] = serde_json::Value::Null;
    std::fs::write(&file, saved.to_string()).unwrap();
    assert!(matches!(s.current().state, BundleState::None(_)));
}

#[test]
fn expired_bundle_rejected() {
    let s = Setup::logged_in();
    s.fake.publish(bundle_until(7, ORG, &s.signer, now() - 1));
    let c = s.current();
    assert!(matches!(&c.state, BundleState::Expired(b) if b.version == 7));
    assert!(
        c.notes.iter().any(|n| n.contains("expired")),
        "{:?}",
        c.notes
    );
}

#[test]
fn server_swapped_key_rejected() {
    let s = Setup::logged_in();
    s.fake.publish(bundle(7, ORG, &s.signer));
    s.current();
    let other = SecretKey::generate();
    s.fake.publish(bundle(9, ORG, &other));
    let c = s.current();
    assert_eq!(cached(&c), 7);
    assert_eq!(c.server_version, Some(9));
    assert!(
        c.notes.iter().any(|n| n.contains("signed")),
        "{:?}",
        c.notes
    );
    // The refused version did not become the highest one seen.
    s.fake.publish(bundle(8, ORG, &s.signer));
    assert_eq!(fresh(&s.current()), 8);
}

#[test]
fn a_saved_bundle_is_checked_against_the_keys_of_today() {
    let s = Setup::logged_in();
    s.fake.publish(bundle(7, ORG, &s.signer));
    s.current();
    let org = s.org_with(&[&SecretKey::generate()]);
    let c = bundle_in(s.state.path(), &org, false);
    assert!(matches!(c.state, BundleState::None(_)), "{:?}", c.state);
}

/// Someone could serve the bundle of a test server that the same key signs for.
#[test]
fn bundle_for_another_server_rejected() {
    let s = Setup::logged_in();
    let own = format!("{}/", s.fake.url.replace("http://", "HTTP://"));
    s.fake.publish(bundle_for(&own, 7, ORG, &s.signer));
    assert_eq!(fresh(&s.current()), 7);

    let other = "https://preci-test.acme.test";
    s.fake.publish(bundle_for(other, 9, ORG, &s.signer));
    let c = s.current();
    assert_eq!(cached(&c), 7);
    let note = c.notes.join("\n");
    assert!(note.contains(other) && note.contains(&s.fake.url), "{note}");
    // The refused version did not become the highest one seen.
    s.fake.publish(bundle_for(&s.fake.url, 8, ORG, &s.signer));
    assert_eq!(fresh(&s.current()), 8);
}

#[test]
fn a_saved_bundle_for_another_server_is_not_used() {
    let s = Setup::logged_in();
    s.fake.publish(bundle_for(&s.fake.url, 7, ORG, &s.signer));
    s.current();
    let file = only_file(&s.state.path().join("bundles"), "json");
    let mut saved: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    let other = bundle_for("https://preci-test.acme.test", 7, ORG, &s.signer);
    saved["envelope"] = serde_json::to_value(other).unwrap();
    std::fs::write(&file, saved.to_string()).unwrap();
    match bundle_in(s.state.path(), &s.org(), false).state {
        BundleState::None(why) => assert!(why.contains("preci-test.acme.test"), "{why}"),
        other => panic!("{other:?}"),
    }
}

#[test]
fn one_server_has_many_spellings() {
    let server = "https://preci.acme.test";
    for same in [
        "https://preci.acme.test/",
        "https://PRECI.Acme.test",
        "HTTPS://preci.acme.test:443/",
    ] {
        assert!(same_server(server, same), "{same}");
        assert!(same_server(same, server), "{same}");
    }
    assert!(same_server("https://a.test/preci", "https://a.test/preci/"));
    for other in [
        "http://preci.acme.test",
        "https://preci.acme.test:8443",
        "https://preci.acme.test/other",
        "https://preci.acme.test.evil.test",
        "https://acme.test",
        "preci.acme.test",
        "",
    ] {
        assert!(!same_server(server, other), "{other}");
    }
    // Nothing that can't be read is the same as anything.
    assert!(!same_server("", ""));
}

#[test]
fn clock_skew_is_named() {
    let s = Setup::logged_in();
    s.fake.publish(bundle(7, ORG, &s.signer));
    for (ahead, words) in [
        (2 * 3600, "off by about 2 hours."),
        (-2 * 3600, "off by about 2 hours."),
        (20 * 60, "off by about 20 minutes."),
        (3 * 86_400, "off by about 3 days."),
    ] {
        s.fake.with(|d| d.clock_ahead = ahead);
        let notes = s.current().notes.join("\n");
        let words = format!("This computer's clock is {words}");
        assert!(notes.contains(&words), "{ahead}: {notes}");
    }
    s.fake.with(|d| d.clock_ahead = 4 * 60);
    assert!(s.current().notes.is_empty());
}

#[test]
fn a_damaged_cache_file_is_not_a_crash() {
    let s = Setup::logged_in();
    s.fake.publish(bundle(7, ORG, &s.signer));
    s.current();
    let file = only_file(&s.state.path().join("bundles"), "json");
    std::fs::write(&file, "{ not json").unwrap();
    assert_eq!(fresh(&s.current()), 7);
}

fn only_file(dir: &Path, extension: &str) -> std::path::PathBuf {
    let found: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|e| e == extension))
        .collect();
    assert_eq!(found.len(), 1, "{found:?}");
    found[0].clone()
}

/// A signature is a statement to one server: the key was enrolled there and nowhere else.
#[test]
fn signs_runs_only_for_the_server_it_is_logged_in_to() {
    let s = Setup::logged_in();
    let client = s.client().unwrap();
    let name = RepoName::parse("acme/app").unwrap();
    let commit = "a".repeat(40);
    let p = predicate();
    let refused = client.sign_run("https://other.example", &name, &commit, &p);
    assert_eq!(refused.unwrap_err(), ClientError::NotLoggedIn);

    let address = format!("{}/", s.fake.url);
    let envelope = client.sign_run(&address, &name, &commit, &p).unwrap();
    let key = s.fake.with(|d| d.device_key.clone().unwrap());
    let run = open_run(&envelope, &PublicKey::parse(&key).unwrap()).unwrap();
    assert_eq!((run.repo, run.commit), (name.to_string(), commit));
    assert_eq!(
        run.predicate.device_id, DEVICE_ID,
        "whatever the caller put there"
    );
}

fn predicate() -> RunPredicate {
    RunPredicate {
        nonce: "nonce-1".into(),
        device_id: "someone-else".into(),
        base_commit: String::new(),
        tree: "b".repeat(40),
        config_hash: "c".repeat(64),
        config_format: CONFIG_FORMAT,
        bundle_version: 7,
        compliance: Compliance::Compliant,
        result: RunResult::Passed,
        checks: Vec::new(),
        guard: Vec::new(),
        platform: Platform {
            os: Os::Linux,
            arch: "x86_64".into(),
            toolchain: Default::default(),
        },
        agent: None,
        preci_version: "0".into(),
        started_at: 0,
        finished_at: 1,
        host_runs: Vec::new(),
    }
}

#[test]
fn llm_run_is_asked_for_and_its_token_stays_out_of_debug() {
    let s = Setup::logged_in();
    let request = LlmRunRequest {
        repo: RepoName::parse("github.com/acme/app").unwrap(),
        commit: "1".repeat(40),
        check: "evals".into(),
        trial: 2,
        budget: Budget {
            tokens: Some(1_000_000),
            micro_usd: None,
        },
    };
    let run = s.client().unwrap().llm_run(&request).unwrap();
    assert_eq!(
        (run.id.as_str(), run.token.as_str()),
        ("run_1", "secret-run-token")
    );
    // The org's cap, which is lower.
    assert_eq!(run.budget.tokens, Some(10_000));
    assert_eq!(run.budget.micro_usd, None);
    assert_eq!(run.expires_at, 1_800_007_200);
    assert!(!format!("{run:?}").contains("secret"), "{run:?}");
    let asked = s.fake.with(|d| d.llm_runs.clone());
    let expected = serde_json::json!({
        "repo": "github.com/acme/app",
        "commit": "1".repeat(40),
        "check": "evals",
        "trial": 2,
        "budget": {"tokens": 1_000_000},
    });
    assert_eq!(asked, [expected]);
}

#[test]
fn refused_llm_run_says_what_to_do() {
    let s = Setup::logged_in();
    s.fake.with(|d| {
        d.refuse = Some(("/api/v1/llm/runs".into(), 403, "model_proxy_off".into()));
    });
    let request = LlmRunRequest {
        repo: RepoName::parse("github.com/acme/app").unwrap(),
        commit: "1".repeat(40),
        check: "evals".into(),
        trial: 1,
        budget: Budget::default(),
    };
    let error = s
        .client()
        .unwrap()
        .llm_run(&request)
        .unwrap_err()
        .to_string();
    assert!(error.contains("the server said model_proxy_off"), "{error}");
}
