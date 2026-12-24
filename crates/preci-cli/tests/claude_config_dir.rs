//! `preci add claude` follows `CLAUDE_CONFIG_DIR`, as Claude Code itself does.

/// A dry run on purpose: it shows where preci would write without writing anything, so this
/// test can never touch the real Claude settings.
#[test]
fn add_claude_installs_into_claude_config_dir() {
    let tmp = tempfile::tempdir().unwrap();
    let claude = tmp.path().join("claude-config");
    let out = preci_testkit::preci_command()
        .args(["add", "claude", "--dry-run"])
        .current_dir(tmp.path())
        .env("HOME", tmp.path())
        .env("USERPROFILE", tmp.path())
        .env("PRECI_CONFIG_DIR", tmp.path().join("config"))
        .env("CLAUDE_CONFIG_DIR", &claude)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let text = String::from_utf8_lossy(&out.stdout);
    for file in [
        claude.join("settings.json"),
        claude.join("skills").join("preci").join("SKILL.md"),
    ] {
        let line = format!("+++ {}", file.display());
        assert!(text.contains(&line), "expected `{line}` in:\n{text}");
    }
    assert!(!claude.exists(), "a dry run writes nothing");
}
