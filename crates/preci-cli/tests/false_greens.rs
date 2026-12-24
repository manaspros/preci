//! Two false greens that the final review proved: a hosted pass of the commit before the push, and a
//! saved pass from before a change of a file's mode.

use std::path::Path;

use preci_testkit::{FixtureRepo, fixture};
use serde_json::json;

fn git_out(dir: &Path, args: &[&str]) -> String {
    let out = preci_testkit::sandboxed("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

struct World {
    fx: FixtureRepo,
    _remote: tempfile::TempDir,
}

impl World {
    /// A repo whose config is on `origin/main`, on a branch with one commit that isn't pushed.
    fn new(config: &str, files: &[(&str, &str)]) -> World {
        let fx = fixture("empty");
        fx.write(".preci.yml", config);
        for (path, text) in files {
            fx.write(path, text);
        }
        let dir = fx.dir.path();
        git_out(dir, &["add", "-A"]);
        git_out(dir, &["commit", "-q", "-m", "checks"]);
        let remote = tempfile::tempdir().unwrap();
        git_out(remote.path(), &["init", "-q", "--bare", "-b", "main"]);
        let url = remote.path().to_string_lossy().into_owned();
        git_out(dir, &["remote", "add", "origin", &url]);
        git_out(dir, &["push", "-q", "origin", "main"]);
        git_out(dir, &["checkout", "-q", "-b", "feat"]);
        fx.write("work.txt", "work\n");
        git_out(dir, &["add", "-A"]);
        git_out(dir, &["commit", "-q", "-m", "work"]);
        World {
            fx,
            _remote: remote,
        }
    }

    fn dir(&self) -> &Path {
        self.fx.dir.path()
    }

    fn preci(&self, args: &[&str]) -> std::process::Output {
        preci_testkit::preci_command()
            .args(args)
            .current_dir(self.dir())
            .output()
            .unwrap()
    }
}

/// Passes when `needed.txt` exists.
const NEEDS_FILE: &str =
    "version: 1\nmode: block\nchecks:\n  fast:\n    run: [git, hash-object, needed.txt]\n";

/// Right after a push GitHub has no run of the new commit yet, and the old one passed.
#[test]
fn ci_wait_does_not_take_the_run_of_the_commit_before() {
    let w = World::new(NEEDS_FILE, &[("needed.txt", "x\n")]);
    let url = "https://github.com/acme/app.git";
    git_out(w.dir(), &["remote", "set-url", "origin", url]);
    let gh = tempfile::tempdir().unwrap();
    let old = "1111111111111111111111111111111111111111";
    let run = json!({"id": 5_000_000_000_u64, "name": "CI", "workflow_id": 9, "head_sha": old,
        "head_branch": "feat", "status": "completed", "conclusion": "success", "run_attempt": 1});
    for query in [
        "branch=feat&per_page=1".to_string(),
        format!("head_sha={old}&per_page=100&page=1"),
    ] {
        let path = format!("repos/acme/app/actions/runs?{query}");
        let plain = |c: char| if c.is_ascii_alphanumeric() { c } else { '_' };
        let name: String = path.chars().map(plain).collect();
        let body = json!({"total_count": 1, "workflow_runs": [&run]});
        std::fs::write(gh.path().join(name), body.to_string()).unwrap();
    }
    let preci = |args: &[&str]| {
        preci_testkit::preci_command()
            .args(args)
            .current_dir(w.dir())
            .env("STUB_GH_DIR", gh.path())
            .env("PRECI_TEST_GH", preci_stubs::gh_path())
            .env("PRECI_TEST_CI_POLL_MS", "20")
            .output()
            .unwrap()
    };
    assert!(preci(&["add", "ci"]).status.success());
    let look = String::from_utf8_lossy(&preci(&["ci"]).stdout).into_owned();
    assert!(look.contains("not your HEAD"), "control: {look}");
    let out = preci(&["ci", "--wait", "--timeout", "300ms"]);
    let said = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(
        out.status.code() != Some(0) || said.contains("not your HEAD"),
        "a pass of another commit: {said}"
    );
}

/// The commit only takes the right to run away from the script that the check starts.
#[test]
fn a_pass_does_not_count_for_a_script_that_may_no_longer_run() {
    let config =
        "version: 1\nmode: block\nchecks:\n  mode:\n    run: [git, grep, -q, x, --, tool.sh]\n";
    let w = World::new(config, &[("tool.sh", "#!/bin/sh\n# x\n")]);
    git_out(w.dir(), &["config", "core.fileMode", "false"]);
    git_out(w.dir(), &["update-index", "--chmod=+x", "tool.sh"]);
    git_out(w.dir(), &["commit", "-q", "-m", "may run"]);
    assert!(w.preci(&["run"]).status.success());
    git_out(w.dir(), &["update-index", "--chmod=-x", "tool.sh"]);
    git_out(w.dir(), &["commit", "-q", "-m", "may not run"]);
    let out = w.preci(&["run", "--json"]);
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["checks"][0]["status"], "passed", "{report}");
}
