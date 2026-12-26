//! A check that is heavy on this computer and that hosted CI runs too: one line offers
//! `preci ci-only`, once.

use std::process::Output;

use preci_testkit::{FixtureRepo, fixture, preci_command};

/// Debug builds take this for the two minutes from which a check counts as long.
const LONG: (&str, &str) = ("PRECI_TEST_HEAVY_MS", "600");
/// The usual time that they report, whatever the runs took: on a busy computer it would change
/// between two runs, and a time that doubled is worth a second offer.
const USUAL: (&str, &str) = ("PRECI_TEST_USUAL_MS", "240000");

fn preci(fx: &FixtureRepo, args: &[&str]) -> Output {
    let mut cmd = preci_command();
    cmd.args(args)
        .current_dir(fx.dir.path())
        .env(LONG.0, LONG.1)
        .env(USUAL.0, USUAL.1);
    cmd.output().unwrap()
}

fn said(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

/// A check `slow` that takes a second, and with `hosted` a workflow that runs the same command.
fn repo(hosted: bool) -> FixtureRepo {
    let fx = fixture("empty");
    let tool = preci_testkit::fake_tool_path()
        .to_string_lossy()
        .replace('\\', "/");
    let quoted = serde_json::to_string(&tool).unwrap();
    fx.write(
        ".preci.yml",
        &format!("version: 1\nchecks:\n  slow:\n    run: [{quoted}, \"--sleep-ms\", \"900\"]\n"),
    );
    if hosted {
        fx.write(
            ".github/workflows/ci.yml",
            &format!(
                "on: [push]\njobs:\n  test:\n    runs-on: ubuntu-latest\n    steps:\n      - run: {tool} --sleep-ms 900\n"
            ),
        );
    }
    // An edited workflow that isn't committed would hold the run.
    git(fx.dir.path(), &["add", "-A"]);
    git(fx.dir.path(), &["commit", "-q", "-m", "checks"]);
    fx
}

const RUN: [&str; 2] = ["run", "--fresh"];
const OFFER: &str = "`slow` usually takes";

/// The first run of a check is left out, so the offer comes with the fourth.
fn runs_until_the_offer(fx: &FixtureRepo) -> String {
    for _ in 0..3 {
        let out = said(&preci(fx, &RUN));
        assert!(!out.contains(OFFER), "{out}");
    }
    said(&preci(fx, &RUN))
}

#[cfg(debug_assertions)]
#[test]
fn a_long_check_that_hosted_ci_runs_is_offered_once() {
    let fx = repo(true);
    let out = runs_until_the_offer(&fx);
    assert!(out.contains(OFFER), "{out}");
    assert!(out.contains("preci ci-only slow"), "{out}");
    assert!(out.contains("ask the user"), "{out}");
    let line = out.lines().find(|l| l.contains(OFFER)).unwrap();
    assert!(line.contains("usually takes 4 min here"), "{line}");
    assert!(line.contains("preci ci-only slow --keep"), "{line}");
    let out = said(&preci(&fx, &RUN));
    assert!(!out.contains(OFFER), "{out}");
}

#[cfg(debug_assertions)]
#[test]
fn without_a_hosted_workflow_that_runs_it_there_is_no_offer() {
    let fx = repo(false);
    let out = runs_until_the_offer(&fx);
    assert!(!out.contains(OFFER), "{out}");
}

#[cfg(debug_assertions)]
#[test]
fn a_no_ends_the_offer_and_changes_no_check() {
    let fx = repo(true);
    let before = std::fs::read_to_string(fx.dir.path().join(".preci.yml")).unwrap();
    let out = preci(&fx, &["ci-only", "slwo", "--keep"]);
    assert!(!out.status.success(), "{}", said(&out));
    let out = preci(&fx, &["ci-only", "slow", "--keep"]);
    assert!(out.status.success(), "{}", preci_testkit::told(&out));
    assert_eq!(
        std::fs::read_to_string(fx.dir.path().join(".preci.yml")).unwrap(),
        before
    );
    let out = runs_until_the_offer(&fx);
    assert!(!out.contains(OFFER), "{out}");
}

fn git(dir: &std::path::Path, args: &[&str]) {
    let mut cmd = preci_testkit::sandboxed("git");
    cmd.args(["-c", "user.name=t", "-c", "user.email=t@example.com"]);
    let out = cmd.args(args).current_dir(dir).output().unwrap();
    assert!(out.status.success(), "git {args:?}: {}", said(&out));
}

/// The push that an agent makes, as its hook sees it.
#[cfg(debug_assertions)]
fn push(fx: &FixtureRepo) -> String {
    use std::io::Write;
    let payload = serde_json::json!({
        "tool_name": "Bash", "tool_input": {"command": "git push"},
        "cwd": fx.dir.path().to_string_lossy(),
    });
    let mut cmd = preci_command();
    cmd.args(["hook", "claude", "pre-tool-use"])
        .current_dir(fx.dir.path())
        .env(LONG.0, LONG.1)
        .env(USUAL.0, USUAL.1)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut child = cmd.spawn().unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(payload.to_string().as_bytes()).unwrap();
    drop(stdin);
    said(&child.wait_with_output().unwrap())
}

#[cfg(debug_assertions)]
#[test]
fn a_green_push_stays_silent_and_the_next_run_still_offers() {
    let fx = repo(true);
    let git = |args: &[&str]| git(fx.dir.path(), args);
    let remote = tempfile::tempdir().unwrap();
    self::git(remote.path(), &["init", "-q", "--bare", "-b", "main"]);
    git(&["remote", "add", "origin", &remote.path().to_string_lossy()]);
    git(&["push", "-q", "-u", "origin", "main"]);
    git(&["switch", "-q", "-c", "feature"]);
    for _ in 0..3 {
        let out = said(&preci(&fx, &RUN));
        assert!(!out.contains(OFFER), "{out}");
    }
    fx.write("work.txt", "work\n");
    git(&["add", "-A"]);
    git(&["commit", "-q", "-m", "work"]);
    let out = push(&fx);
    assert!(!out.contains(OFFER), "{out}");
    let out = said(&preci(&fx, &["run"]));
    assert!(out.contains(OFFER), "{out}");
}

/// Before any run: `preci init` names what the repo shows to be heavy, and changes nothing about
/// it without a person.
#[test]
fn init_names_likely_heavy_checks_and_leaves_them_here_without_a_person() {
    let fx = fixture("empty");
    fx.write("Cargo.toml", "[workspace]\nmembers = []\n");
    fx.write(
        ".github/workflows/ci.yml",
        "on: [push]\njobs:\n  build:\n    runs-on: ubuntu-latest\n    steps:\n      - run: cargo build --release\n",
    );
    let out = preci(&fx, &["init", "--yes"]);
    let text = said(&out);
    assert!(out.status.success(), "{text}");
    assert!(text.contains("Likely heavy on this computer:"), "{text}");
    assert!(
        text.contains(
            "builds a Rust workspace in release mode; a workflow of this repo runs it too"
        ),
        "{text}"
    );
    assert!(text.contains("ask the user first"), "{text}");
    let file = std::fs::read_to_string(fx.dir.path().join(".preci.yml")).unwrap();
    assert!(!file.contains("where: remote"), "{file}");
}
