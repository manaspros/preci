//! Sharing flaky-test fingerprints with the org server, against a stand-in server.

mod support;

use std::path::PathBuf;
use std::time::{Duration, Instant};

use preci_client::fingerprints::{Seen, known_flaky_in, queue_in};
use preci_client::login::{LoginHow, Screen, login_in};
use preci_core::repo_name::RepoName;
use serde_json::{Value, json};
use support::Fake;
use tempfile::TempDir;

const FP: &str = "0123456789abcdef";
const FP2: &str = "fedcba9876543210";

struct Setup {
    fake: Fake,
    state: TempDir,
}

impl Setup {
    fn logged_in() -> Setup {
        let s = Setup {
            fake: Fake::start(),
            state: tempfile::tempdir().unwrap(),
        };
        s.fake.with(|d| d.enroll_token = Some("once".into()));
        let screen = Screen {
            say: &|_| {},
            open: &|_| false,
            wait: Duration::from_secs(10),
        };
        let how = LoginHow::EnrollToken("once".into());
        login_in(s.state.path(), &s.fake.url, how, &screen).unwrap();
        s.fake.with(|d| d.requests.clear());
        s
    }

    fn queue(&self, repo: &str, seen: &[Seen]) {
        queue_in(self.state.path(), &self.fake.url, &name(repo), seen);
    }

    fn known(&self, repo: &str) -> Vec<String> {
        let fps = [FP.to_string(), FP2.to_string()];
        known_flaky_in(self.state.path(), &self.fake.url, &name(repo), &fps)
            .into_iter()
            .collect()
    }

    /// The bodies of the reports the server got.
    fn reports(&self) -> Vec<Value> {
        self.fake.with(|d| d.reports.clone())
    }

    fn saved_file(&self) -> PathBuf {
        let dir = self.state.path().join("fingerprints");
        std::fs::read_dir(dir)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .find(|p| p.extension().is_some_and(|e| e == "json"))
            .unwrap()
    }
}

fn name(repo: &str) -> RepoName {
    RepoName::parse(repo).unwrap()
}

fn seen(fingerprint: &str, passed: bool) -> Seen {
    Seen {
        fingerprint: fingerprint.into(),
        commit: "a".repeat(40),
        passed,
    }
}

fn sent(fingerprint: &str, passed: bool) -> Value {
    json!({"fingerprint": fingerprint, "commit": "a".repeat(40), "passed": passed})
}

#[test]
fn queued_results_go_with_the_next_call() {
    let s = Setup::logged_in();
    s.fake
        .with(|d| d.flaky = vec![FP.into(), "1111111111111111".into()]);
    s.queue("acme/app", &[seen(FP, false), seen(FP, true)]);
    assert!(s.reports().is_empty(), "queuing alone calls nobody");

    // Only the ones that were asked about.
    assert_eq!(s.known("acme/app"), [FP]);
    let app = json!({"repo": "github.com/acme/app", "seen": [sent(FP, false), sent(FP, true)]});
    assert_eq!(s.reports(), [app]);

    // Sent once.
    s.known("acme/app");
    assert_eq!(s.reports().len(), 1);
}

#[test]
fn each_repo_is_reported_as_itself() {
    let s = Setup::logged_in();
    s.queue("acme/app", &[seen(FP, false)]);
    s.queue("acme/web", &[seen(FP2, false)]);
    s.known("acme/app");
    assert_eq!(
        s.reports(),
        [
            json!({"repo": "github.com/acme/app", "seen": [sent(FP, false)]}),
            json!({"repo": "github.com/acme/web", "seen": [sent(FP2, false)]}),
        ]
    );
}

#[test]
fn a_saved_copy_is_used_for_an_hour() {
    let s = Setup::logged_in();
    s.fake.with(|d| d.flaky = vec![FP.into()]);
    assert_eq!(s.known("acme/app"), [FP]);
    s.fake.with(|d| {
        d.flaky.clear();
        d.requests.clear();
    });
    assert_eq!(s.known("acme/app"), [FP]);
    assert!(s.fake.requests().is_empty(), "{:?}", s.fake.requests());

    // An hour later the server is asked again.
    let path = s.saved_file();
    let mut saved: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    let fetched = &mut saved["known"]["github.com/acme/app"]["fetched_at"];
    *fetched = json!(fetched.as_i64().unwrap() - 3601);
    std::fs::write(&path, saved.to_string()).unwrap();
    assert_eq!(s.known("acme/app"), Vec::<String>::new());
}

#[test]
fn client_offline_changes_nothing() {
    let mut s = Setup::logged_in();
    s.fake.with(|d| d.flaky = vec![FP.into()]);
    assert_eq!(s.known("acme/app"), [FP]);
    s.fake.stop();

    // What was fetched still counts, and what is queued waits.
    s.queue("acme/app", &[seen(FP2, false)]);
    let started = Instant::now();
    assert_eq!(s.known("acme/app"), [FP]);
    assert_eq!(s.known("acme/web"), Vec::<String>::new());
    assert!(started.elapsed() < Duration::from_secs(5));
    let saved = std::fs::read_to_string(s.saved_file()).unwrap();
    assert!(saved.contains(FP2), "{saved}");

    // A copy older than an hour isn't used.
    let saved: Value = serde_json::from_str(&saved).unwrap();
    let mut old = saved.clone();
    old["known"]["github.com/acme/app"]["fetched_at"] = json!(0);
    std::fs::write(s.saved_file(), old.to_string()).unwrap();
    assert_eq!(s.known("acme/app"), Vec::<String>::new());
}

#[test]
fn a_slow_server_is_not_waited_for() {
    let s = Setup::logged_in();
    s.fake.with(|d| {
        d.flaky = vec![FP.into()];
        d.slow = Duration::from_secs(3);
    });
    let started = Instant::now();
    assert_eq!(s.known("acme/app"), Vec::<String>::new());
    let took = started.elapsed();
    assert!(took >= Duration::from_millis(900), "{took:?}");
    assert!(took < Duration::from_millis(2500), "{took:?}");
}

#[test]
fn results_wait_while_the_server_refuses_them() {
    let s = Setup::logged_in();
    let path = "/api/v1/fingerprints".to_string();
    s.fake
        .with(|d| d.refuse = Some((path, 500, "internal".into())));
    s.queue("acme/app", &[seen(FP, false)]);
    s.known("acme/app");
    s.fake.with(|d| d.refuse = None);
    s.known("acme/app");
    assert_eq!(s.reports().len(), 1);
}

#[test]
fn no_test_names_or_messages_are_sent() {
    let s = Setup::logged_in();
    let mut name_as_fingerprint = seen("test_login fails: bad password", false);
    name_as_fingerprint.commit = "a".repeat(40);
    let mut dirty = seen(FP2, false);
    dirty.commit.push_str("+dirty");
    s.queue("acme/app", &[name_as_fingerprint, dirty, seen(FP, false)]);
    s.known("acme/app");
    assert_eq!(
        s.reports(),
        [json!({"repo": "github.com/acme/app", "seen": [sent(FP, false)]})]
    );
    let saved = std::fs::read_to_string(s.saved_file()).unwrap();
    assert!(!saved.contains("password"), "{saved}");
}

#[test]
fn another_server_gets_nothing() {
    let a = Setup::logged_in();
    let b = Setup::logged_in();
    queue_in(
        a.state.path(),
        &a.fake.url,
        &name("acme/app"),
        &[seen(FP, false)],
    );
    // The same computer, asking about a repo of the other org.
    let fps = [FP.to_string()];
    known_flaky_in(a.state.path(), &b.fake.url, &name("other/app"), &fps);
    assert!(a.reports().is_empty());
    assert!(b.reports().is_empty(), "not logged in there, so no call");
    assert!(b.fake.requests().is_empty());
}
