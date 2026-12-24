//! Review G: `preci verify` signs nothing about a commit that this computer could not check. The
//! server is the stand-in of `preci-client`.

#![cfg(debug_assertions)]

#[path = "../../preci-client/tests/support/mod.rs"]
mod support;

use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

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
    assert!(out.status.success(), "{}", text(&out));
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
    fn new(args: &str) -> Place {
        const GITHUB: &str = "https://github.com/acme/web.git";
        let (fake, signer) = (Fake::start(), SecretKey::generate());
        fake.with(|d| d.enroll_token = Some("once".into()));
        ok(preci_command().args(["login", &fake.url, "--enroll-token", "once"]));
        let tool = fake_tool_path().to_string_lossy().replace('\\', "/");
        let policy = format!(
            "name: acme\nallow: [[\"{tool}\"], [git]]\nstage: enforce\nmode: block\nguard: warn\nchecks:\n  build: {{ run: [\"{tool}\", {args}] }}\n"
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

#[test]
fn a_commit_that_was_not_checked_is_not_signed() {
    let place = Place::new("--say, No space left on device, --exit, \"1\"");
    let verify = |free: &str| {
        let out = ran(place.preci(&["verify"]).env("PRECI_TEST_DISK_MB", free));
        assert!(!out.status.success(), "{}", text(&out));
        text(&out)
    };
    let said = verify("10");
    assert!(said.contains("NOT CHECKED"), "{said}");
    assert_eq!(place.sent(), 0, "{said}");
    // The same failure with room on the disk is a result, and it is signed as failed.
    let said = verify("90000");
    assert_eq!(place.sent(), 1, "{said}");
}

/// A run in the background signs nothing, so the push of an agent must not take that way here.
#[test]
fn a_push_of_an_agent_is_signed_too() {
    let place = Place::new("--exit, \"0\"");
    let root = place.repo.path();
    let hook = root.join(".git/hooks/pre-push");
    std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
    let script = preci_agents::githook::script(&preci_testkit::preci_exe());
    std::fs::write(&hook, script).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    git(root, &["checkout", "-q", "-b", "feature"]);
    std::fs::write(root.join("new.txt"), "x").unwrap();
    git(root, &["add", "-A"]);
    git(root, &["commit", "-q", "-m", "new"]);
    let mut push = sandboxed("git");
    push.current_dir(root)
        .args(["push", "origin", "feature"])
        .env("PRECI_TEST_POLL_MS", "50")
        .env("PRECI_AGENT_TIMEOUT", "5m")
        .stdin(Stdio::null());
    let out = push.output().unwrap();
    assert!(out.status.success(), "{}", text(&out));
    let started = Instant::now();
    while place.sent() == 0 {
        assert!(
            started.elapsed().as_secs() < 60,
            "never sent: {}",
            text(&out)
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}
