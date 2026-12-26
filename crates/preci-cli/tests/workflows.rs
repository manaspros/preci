//! `preci policy workflows`, through the real binary, and the text the docs must carry.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Output;

use preci_testkit::{preci_command, sandboxed};
use tempfile::TempDir;

/// The `hosted` list that matches `templates/migration/after.yml`.
const LIST: &str = "hosted:
  - { id: ci.yml/test, leg: ubuntu-latest, name: test (ubuntu-latest), os: linux }
  - { id: ci.yml/test, leg: windows-latest, name: test (windows-latest), os: windows }
";

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn template(name: &str) -> String {
    fs::read_to_string(root().join("templates/migration").join(name))
        .unwrap()
        .replace("\r\n", "\n")
}

/// A git repo with `ci.yml` and a `.preci.yml` holding `list`.
fn repo(workflow: &str, list: &str) -> TempDir {
    let dir = tempfile::tempdir().unwrap();
    let out = sandboxed("git")
        .args(["init", "-q", "-b", "main"])
        .arg(dir.path())
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", preci_testkit::told(&out));
    fs::create_dir_all(dir.path().join(".github/workflows")).unwrap();
    fs::write(dir.path().join(".github/workflows/ci.yml"), workflow).unwrap();
    fs::write(dir.path().join(".preci.yml"), format!("version: 1\n{list}")).unwrap();
    dir
}

fn run(dir: &TempDir, args: &[&str]) -> Output {
    preci_command()
        .args(["policy", "workflows"])
        .args(args)
        .current_dir(dir.path())
        .output()
        .unwrap()
}

fn text(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

/// The check fails and says `want`.
fn reported(workflow: &str, list: &str, want: &str) {
    let out = run(&repo(workflow, list), &[]);
    let said = text(&out);
    assert_eq!(out.status.code(), Some(1), "{said}");
    assert!(said.contains(want), "no `{want}` in:\n{said}");
}

#[test]
fn migrated_example_is_clean() {
    let out = run(&repo(&template("after.yml"), LIST), &[]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
}

#[test]
fn pull_request_trigger_is_reported() {
    reported(
        &template("before.yml"),
        LIST,
        "still runs on every push to a PR",
    );
}

#[test]
fn job_missing_from_list_is_reported() {
    let extra = format!(
        "{}  lint:\n    runs-on: ubuntu-latest\n    steps: []\n",
        template("after.yml")
    );
    reported(&extra, LIST, "`ci.yml/lint` is not in `hosted`");
}

#[test]
fn listed_job_missing_from_file_is_reported() {
    let list = format!("{LIST}  - {{ id: ci.yml/build, name: build, os: linux }}\n");
    reported(
        &template("after.yml"),
        &list,
        "`ci.yml/build`, but ci.yml has no job `build`",
    );
}

#[test]
fn missing_dispatch_input_is_reported() {
    let without = template("after.yml").replace("      preci_legs:\n", "      other:\n");
    reported(&without, LIST, "has no `preci_legs` input");
}

#[test]
fn missing_push_trigger_is_reported() {
    let without = template("after.yml").replace("  push:\n    branches: [main]\n", "");
    reported(
        &without,
        LIST,
        "does not run on a push to the default branch",
    );
}

#[test]
fn job_name_mismatch_is_reported() {
    let list = LIST.replace("name: test (ubuntu-latest)", "name: test");
    reported(
        &template("after.yml"),
        &list,
        "GitHub shows it as `test (ubuntu-latest)`",
    );
}

#[test]
fn fix_list_prints_a_block_that_checks_clean() {
    let dir = repo(&template("after.yml"), "");
    let out = run(&dir, &["--fix-list"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    let block = String::from_utf8(out.stdout).unwrap();
    assert!(block.starts_with("hosted:\n"), "{block}");
    fs::write(
        dir.path().join(".preci.yml"),
        format!("version: 1\n{block}"),
    )
    .unwrap();
    let out = run(&dir, &[]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
}

#[test]
fn every_report_ends_with_a_command() {
    let out = run(&repo(&template("before.yml"), LIST), &[]);
    let said = text(&out);
    let last = said.trim_end().lines().last().unwrap();
    assert!(last.ends_with("`preci policy workflows`."), "{said}");
}

/// §3's `verified` row, word for word.
const VERIFIED_ROW: &str = "| `verified` (org server) | The CLI signs an attestation, the server verifies it, and the server's GitHub App posts the `preci/verified` check run. That check is required, with the App pinned as its expected source. | Who claimed which result, for which commit and tree, under which approved config. **It doesn't prove** the run was honest on a machine the developer controls, and it isn't SLSA Build L2. The docs say this plainly. |";

#[test]
fn docs_carry_the_trust_table() {
    for doc in ["SECURITY.md", "docs/getting-started/org-self-host.md"] {
        let text = fs::read_to_string(root().join(doc)).unwrap();
        assert!(
            text.lines().any(|line| line.trim_end() == VERIFIED_ROW),
            "{doc} does not carry the `verified` row of the trust table"
        );
    }
}
