//! Neither a person's own git settings nor `.gitattributes` may blind the guard.

use preci_core::git::Repo;
use preci_core::report::GuardRule;
use preci_guard::{GuardConfig, evaluate};
use preci_testkit::fixture;

fn git(repo: &Repo, args: &[&str]) {
    let out = repo
        .command()
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "{args:?}: {out:?}");
}

/// Whether the guard sees that a test got skipped, with the git setting `key` = `value`.
fn sees_the_skip(key: &str, value: &str) -> bool {
    let fx = fixture("empty");
    fx.write(
        "tests/a.test.ts",
        "it('a', () => { expect(1).toBe(1); });\n",
    );
    git(&fx.repo, &["add", "-A"]);
    git(&fx.repo, &["commit", "-q", "-m", "test"]);
    if !key.is_empty() {
        git(&fx.repo, &["config", key, value]);
    }
    fx.write(
        "tests/a.test.ts",
        "it.skip('a', () => { expect(1).toBe(1); });\n",
    );
    evaluate(&fx.repo, Some("HEAD"), &GuardConfig::default(), None, None)
        .iter()
        .any(|f| f.rule == GuardRule::SkipMarkerAdded)
}

#[test]
fn the_guard_sees_a_skip_with_plain_git() {
    assert!(sees_the_skip("", ""));
}

#[test]
fn the_guard_sees_a_skip_with_mnemonic_prefixes() {
    assert!(sees_the_skip("diff.mnemonicPrefix", "true"));
}

#[test]
fn the_guard_sees_a_skip_without_prefixes() {
    assert!(sees_the_skip("diff.noprefix", "true"));
}

#[test]
fn the_guard_sees_a_skip_with_another_diff_program() {
    assert!(sees_the_skip("diff.external", "echo"));
}

#[test]
fn the_guard_sees_a_skip_with_other_settings() {
    for (key, value) in [
        ("color.diff", "always"),
        ("color.ui", "always"),
        ("diff.renames", "false"),
        ("core.quotePath", "true"),
        ("diff.relative", "true"),
        ("diff.orderFile", "no-such-file"),
        ("diff.interHunkContext", "9"),
        ("diff.context", "9"),
        ("diff.wsErrorHighlight", "all"),
        ("log.showSignature", "true"),
    ] {
        assert!(sees_the_skip(key, value), "{key}={value}");
    }
}

/// `textconv` shows something else than what is in the file.
#[test]
fn the_guard_sees_a_skip_behind_a_converter() {
    let fx = fixture("empty");
    fx.write(
        "tests/a.test.ts",
        "it('a', () => { expect(1).toBe(1); });\n",
    );
    fx.write(".gitattributes", "*.ts diff=odd\n");
    git(&fx.repo, &["add", "-A"]);
    git(&fx.repo, &["commit", "-q", "-m", "test"]);
    git(
        &fx.repo,
        &["config", "diff.odd.textconv", "git --version #"],
    );
    git(&fx.repo, &["config", "diff.odd.command", "echo"]);
    fx.write(
        "tests/a.test.ts",
        "it.skip('a', () => { expect(1).toBe(1); });\n",
    );
    let found = evaluate(&fx.repo, Some("HEAD"), &GuardConfig::default(), None, None);
    assert!(
        found.iter().any(|f| f.rule == GuardRule::SkipMarkerAdded),
        "{found:?}"
    );
}

/// A line in `.gitattributes` makes git show the test files as binary.
#[test]
fn the_guard_sees_a_skip_in_a_file_that_git_does_not_show() {
    for attribute in ["-diff", "binary"] {
        let fx = fixture("empty");
        fx.write(
            "tests/a.test.ts",
            "it('a', () => { expect(1).toBe(1); });\n",
        );
        git(&fx.repo, &["add", "-A"]);
        git(&fx.repo, &["commit", "-q", "-m", "test"]);
        fx.write(".gitattributes", &format!("*.test.ts {attribute}\n"));
        fx.write(
            "tests/a.test.ts",
            "it.skip('a', () => { expect(1).toBe(1); });\n",
        );
        let found = evaluate(&fx.repo, Some("HEAD"), &GuardConfig::default(), None, None);
        assert!(
            found.iter().any(|f| f.rule == GuardRule::SkipMarkerAdded),
            "{attribute}: {found:?}"
        );
    }
}
