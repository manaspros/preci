//! Review G, last recheck: what a signature says about a check that passed on its second try.

#![cfg(debug_assertions)]

#[path = "../../preci-client/tests/support/mod.rs"]
mod support;

use std::path::Path;
use std::process::{Command, Output, Stdio};

use preci_attest::keys::SecretKey;
use preci_testkit::{fake_tool_path, preci_command, sandboxed};
use support::{Fake, bundle};

fn ran(cmd: &mut Command) -> Output {
    for name in [
        "CLAUDECODE",
        "CODEX_SANDBOX",
        "CURSOR_AGENT",
        "COPILOT_AGENT",
        "PRECI_HUMAN",
        "PRECI_AGENT_TIMEOUT",
    ] {
        cmd.env_remove(name);
    }
    cmd.stdin(Stdio::null()).output().unwrap()
}

fn text(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

#[track_caller]
fn ok(cmd: &mut Command) {
    let out = ran(cmd);
    assert!(out.status.success(), "{}", preci_testkit::told(&out));
}

fn git(dir: &Path, args: &[&str]) {
    ok(sandboxed("git")
        .current_dir(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
        .args(args));
}

/// A repo of an org whose policy has one check, `build`.
struct Place {
    fake: Fake,
    repo: tempfile::TempDir,
    _remote: tempfile::TempDir,
}

impl Place {
    fn new(run: &str) -> Place {
        const GITHUB: &str = "https://github.com/acme/web.git";
        let (fake, signer) = (Fake::start(), SecretKey::generate());
        fake.with(|d| d.enroll_token = Some("once".into()));
        ok(preci_command().args(["login", &fake.url, "--enroll-token", "once"]));
        let tool = fake_tool_path().to_string_lossy().replace('\\', "/");
        let policy = format!(
            "name: acme\nallow: [[\"{tool}\"], [git]]\nstage: enforce\nmode: block\nguard: warn\nchecks:\n  build: {{ run: {run}, rerun_failed: 0 }}\n"
        );
        fake.publish(bundle(1, &[("org.yml", &policy)], &signer));

        let (repo, remote) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let root = repo.path();
        git(remote.path(), &["init", "-q", "--bare", "-b", "main"]);
        git(root, &["init", "-q", "-b", "main"]);
        git(root, &["remote", "add", "origin", GITHUB]);
        let bare = remote.path().to_string_lossy().replace('\\', "/");
        git(root, &["config", &format!("url.{bare}.insteadOf"), GITHUB]);
        let config = format!(
            "org: {{ server: \"{}\", bundle_keys: [\"{}\"] }}\n",
            fake.url,
            signer.public()
        );
        std::fs::write(root.join(".preci.yml"), config).unwrap();
        git(root, &["add", "-A"]);
        git(root, &["commit", "-q", "-m", "x"]);
        git(root, &["push", "-q", "origin", "main"]);
        let place = Place {
            fake,
            repo,
            _remote: remote,
        };
        ok(place
            .preci(&["approve", "policy"])
            .env("PRECI_TEST_APPROVE_CODE", "amber-fern"));
        place
    }

    fn preci(&self, args: &[&str]) -> Command {
        let mut cmd = preci_command();
        cmd.current_dir(self.repo.path())
            .args(args)
            .env("PRECI_TEST_POLL_MS", "50")
            .env_remove("PRECI_TEST_APPROVE_CODE");
        cmd
    }

    fn sent(&self) -> usize {
        self.fake.with(|d| d.submitted.len())
    }
}

/// The first try fails, with or without room for it on the computer; the second one passes.
fn verified(short: bool) -> (Output, usize) {
    let dir = tempfile::tempdir().unwrap();
    let at = dir.path().to_string_lossy().replace('\\', "/");
    std::fs::write(dir.path().join("computer"), "16000 12000 8").unwrap();
    std::fs::write(dir.path().join("high"), "16000 12000 8").unwrap();
    let left = if short { 300 } else { 12000 };
    std::fs::write(dir.path().join("low"), format!("16000 {left} 8")).unwrap();
    let set = |name: &str| format!("cp {at}/{name} {at}/n; mv -f {at}/n {at}/computer");
    let script = format!(
        "if [ -f {at}/once ]; then exit 0; fi; touch {at}/once; {}; sleep 2; echo MemoryError; echo not ok 2 - adds; {}; exit 1",
        set("low"),
        set("high")
    );
    let place = Place::new(&format!("[git, \"-c\", \"alias.p=!{script}\", p]"));
    let out = ran(place
        .preci(&["verify"])
        .env("PRECI_TEST_MACHINE", dir.path().join("computer")));
    (out, place.sent())
}

#[test]
fn a_failure_that_only_speaks_of_memory_is_never_signed_as_a_pass() {
    let (out, _) = verified(false);
    assert!(!out.status.success(), "{}", text(&out));
}

/// Allowed by the ruling. This shows that it happens, and that the developer hears of it.
#[test]
fn a_signed_pass_of_a_second_try_says_so() {
    let (out, sent) = verified(true);
    let said = text(&out);
    assert!(out.status.success() && sent == 1, "{said}");
    assert!(said.contains("runs once more"), "{said}");
}
