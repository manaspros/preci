//! Small things a person reads: one kind of slash, what is on, what a removal did.

use std::fs;
use std::path::Path;

use preci_testkit::{FixtureRepo, fixture, preci_command};

fn said(dir: &Path, args: &[&str]) -> String {
    let out = preci_command()
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    let (o, e) = (&out.stdout, &out.stderr);
    format!(
        "{}{}",
        String::from_utf8_lossy(o),
        String::from_utf8_lossy(e)
    )
}

fn repo() -> FixtureRepo {
    fixture("node-vitest")
}

#[cfg(windows)]
#[test]
fn a_path_has_one_kind_of_slash() {
    let fx = repo();
    let dir = fx.dir.path();
    for args in [
        &["add", "git-hook", "--dry-run"][..],
        &["add", "claude", "--project"],
        &["add", "git-hook"],
        &["status"],
        &["doctor"],
        &["remove", "git-hook"],
    ] {
        let text = said(dir, args);
        // A path starts at its drive and ends where the sentence goes on.
        let rest = text.split(":\\").chain(text.split(":/")).skip(1);
        let paths = rest.map(|t| t.split([' ', '\n', ')', '"', ',']).next().unwrap());
        for path in paths {
            assert!(
                !(path.contains('/') && path.contains('\\')),
                "{args:?}: {path}\n{text}"
            );
        }
    }
}

#[test]
fn a_removal_names_the_files_and_a_dry_run_shows_the_change() {
    let fx = repo();
    let dir = fx.dir.path();
    said(dir, &["add", "git-hook"]);
    let hook = fs::read_to_string(fx.repo.common_dir.join("hooks").join("pre-push")).unwrap();
    let shebang = hook.lines().next().unwrap();
    let dry = said(dir, &["remove", "git-hook", "--dry-run"]);
    assert!(dry.contains(&format!("-{shebang}")), "{dry}");
    let real = said(dir, &["remove", "git-hook"]);
    assert!(!real.contains(shebang), "{real}");
    let first = real.lines().next().unwrap();
    assert!(
        first.starts_with("deleted ") && first.ends_with("pre-push"),
        "{real}"
    );
    assert!(real.lines().count() < 5, "{real}");

    said(dir, &["remove", "guard"]);
    let on = said(dir, &["add", "guard"]);
    assert!(on.contains("+++"), "an add still shows its change: {on}");
}

#[test]
fn the_plain_list_offers_only_what_is_not_on() {
    let fx = repo();
    let dir = fx.dir.path();
    let list = said(dir, &[]);
    assert!(list.contains("\nAlready on: guard, flaky.\n"), "{list}");
    assert!(!list.contains("preci add guard"), "{list}");
    assert!(!list.contains("preci add flaky"), "{list}");

    // What is on and broken is worth adding again.
    said(dir, &["add", "git-hook"]);
    assert!(said(dir, &[]).contains("Already on: guard, git-hook, flaky."));
    let hook = fx.repo.common_dir.join("hooks").join("pre-push");
    fs::write(hook, "#!/bin/sh\n").unwrap();
    assert!(said(dir, &[]).contains("preci add git-hook"));
}

#[test]
fn both_beta_agents_say_so_in_the_lists() {
    let fx = repo();
    for args in [&["add"][..], &[]] {
        let text = said(fx.dir.path(), args);
        for name in ["same, for Copilot CLI", "same, for Cursor"] {
            assert!(text.contains(&format!("{name} (beta)")), "{args:?}: {text}");
        }
    }
}

#[test]
fn the_help_of_add_is_about_any_part() {
    let help = said(repo().dir.path(), &["--help"]);
    assert!(!help.contains("into a coding agent"), "{help}");
    assert!(help.contains("Add a part of preci"), "{help}");
}

#[test]
fn explain_guard_lists_its_rules() {
    let fx = repo();
    let text = said(fx.dir.path(), &["explain", "guard"]);
    assert!(!text.contains("is not a guard rule"), "{text}");
    for rule in [
        "skip-marker-added",
        "test-count-drop",
        "test-file-deleted",
        "assertions-reduced",
        "protected-file-edited",
        "suppression-added",
    ] {
        assert!(text.contains(&format!("\n  {rule}: ")), "{rule}: {text}");
    }
    assert!(text.contains("`preci remove guard`"), "{text}");
}
