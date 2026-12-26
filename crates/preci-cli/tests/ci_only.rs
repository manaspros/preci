//! `preci ci-only`: leave a check to hosted CI with one command.

use std::path::Path;
use std::process::Output;

use preci_core::config::{Where, parse_config};
use preci_testkit::{FixtureRepo, fixture, preci_command};

const FILE: &str = "# Ours\nversion: 1\nchecks:\n  # Quick\n  lint: { run: [a], kind: lint }\n  e2e:\n    # Needs a browser\n    run: [b]\n    timeout: 40m\nmode: warn\n";

fn ci_only(dir: &Path, args: &[&str]) -> Output {
    let mut cmd = preci_command();
    cmd.arg("ci-only").args(args).current_dir(dir);
    cmd.output().unwrap()
}

fn text(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn file(fx: &FixtureRepo) -> String {
    std::fs::read_to_string(fx.dir.path().join(".preci.yml")).unwrap()
}

fn place(fx: &FixtureRepo, name: &str) -> Where {
    parse_config(&file(fx)).unwrap().checks[name].r#where
}

#[test]
fn one_line_is_added_and_taken_back() {
    let fx = fixture("empty");
    for name in ["e2e", "lint"] {
        fx.write(".preci.yml", FILE);
        let out = ci_only(fx.dir.path(), &[name]);
        assert!(out.status.success(), "{}", preci_testkit::told(&out));
        assert_eq!(place(&fx, name), Where::Remote);
        assert!(file(&fx).contains("# Needs a browser"), "{}", file(&fx));
        let out = ci_only(fx.dir.path(), &[name, "--undo"]);
        assert!(out.status.success(), "{}", preci_testkit::told(&out));
        assert_eq!(file(&fx), FILE);
    }
}

#[test]
fn a_file_with_windows_line_ends_keeps_them() {
    let fx = fixture("empty");
    fx.write(".preci.yml", &FILE.replace('\n', "\r\n"));
    let out = ci_only(fx.dir.path(), &["e2e"]);
    assert!(out.status.success(), "{}", preci_testkit::told(&out));
    assert_eq!(place(&fx, "e2e"), Where::Remote);
    assert!(!file(&fx).replace("\r\n", "").contains('\n'));
}

#[test]
fn an_unknown_check_changes_nothing_and_names_the_others() {
    let fx = fixture("empty");
    fx.write(".preci.yml", FILE);
    let out = ci_only(fx.dir.path(), &["e3e"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(text(&out).contains("lint, e2e"), "{}", text(&out));
    assert_eq!(file(&fx), FILE);
}

/// Without a file preci detects the checks, so the command writes the file that says so.
#[test]
fn detected_checks_are_saved_first() {
    let fx = fixture("empty");
    fx.write(
        "package.json",
        "{\"scripts\": {\"lint\": \"eslint .\", \"test\": \"vitest run\"}}\n",
    );
    let out = ci_only(fx.dir.path(), &["test"]);
    assert!(out.status.success(), "{}", preci_testkit::told(&out));
    assert_eq!(place(&fx, "test"), Where::Remote);
    assert_eq!(place(&fx, "lint"), Where::Local);
}

/// Nothing would run it any more, so that has to be said.
#[test]
fn it_says_when_the_repo_has_no_hosted_ci() {
    let fx = fixture("empty");
    fx.write(".preci.yml", FILE);
    let said = text(&ci_only(fx.dir.path(), &["e2e"]));
    assert!(said.contains("no GitHub workflow"), "{said}");
    fx.write(".github/workflows/ci.yml", "on: push\njobs: {}\n");
    let said = text(&ci_only(fx.dir.path(), &["lint"]));
    assert!(!said.contains("no GitHub workflow"), "{said}");
}

#[test]
fn keep_says_when_the_check_is_left_to_hosted_ci_already() {
    let fx = fixture("empty");
    fx.write(".preci.yml", FILE);
    assert!(ci_only(fx.dir.path(), &["lint"]).status.success());
    let out = ci_only(fx.dir.path(), &["lint", "--keep"]);
    assert!(
        !text(&out).contains("stays on this computer"),
        "{}",
        text(&out)
    );
    assert!(
        text(&out).contains("`preci ci-only lint --undo`"),
        "{}",
        text(&out)
    );
    assert_eq!(place(&fx, "lint"), Where::Remote);
}

#[test]
fn a_workflow_that_may_not_run_the_check_is_warned_about() {
    let fx = fixture("empty");
    let workflow = |on: &str| {
        format!("on: {on}\njobs:\n  t:\n    runs-on: ubuntu-latest\n    steps:\n      - run: a\n")
    };
    for (on, warned) in [
        ("{ push: { paths: ['docs/**'] } }", true),
        ("[push]", false),
    ] {
        fx.write(".preci.yml", FILE);
        fx.write(".github/workflows/ci.yml", &workflow(on));
        let out = ci_only(fx.dir.path(), &["lint"]);
        assert!(out.status.success(), "{}", preci_testkit::told(&out));
        assert_eq!(
            text(&out).contains("nothing does now"),
            warned,
            "{on}: {}",
            text(&out)
        );
    }
}
