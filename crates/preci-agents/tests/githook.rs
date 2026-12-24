//! Git pre-push hook installer.

use std::fs;
use std::path::Path;
use std::process::Command;

use preci_agents::githook::{GitHookPart, script};
use preci_agents::{InstallCtx, apply, remove};
use preci_testkit::{FixtureRepo, fixture};

fn ctx_for(fx: &FixtureRepo, cfg: &Path) -> InstallCtx {
    InstallCtx {
        home: cfg.join("home"),
        config_dir: cfg.join("cfg"),
        preci_exe: cfg.join("bin").join("preci.exe"),
        repo: Some(fx.repo.clone()),
    }
}

fn hook_path(fx: &FixtureRepo) -> std::path::PathBuf {
    fx.repo.common_dir.join("hooks").join("pre-push")
}

#[test]
fn githook_installs_and_removes_byte_for_byte() {
    let fx = fixture("empty");
    let cfg = tempfile::tempdir().unwrap();
    let ctx = ctx_for(&fx, cfg.path());
    let part = GitHookPart::new();
    assert!(part.advice(&ctx).unwrap().is_none());
    apply(&[&part], &ctx, false).unwrap();
    let text = fs::read_to_string(hook_path(&fx)).unwrap();
    assert_eq!(text, script(&ctx.preci_exe));
    assert!(text.starts_with("#!/bin/sh\n"));
    assert!(text.contains("hook git pre-push \"$@\""), "{text}");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(hook_path(&fx)).unwrap().permissions().mode();
        assert_eq!(mode & 0o111, 0o111, "the hook must be executable");
    }
    // Installing again is fine (the file is preci's own).
    apply(&[&part], &ctx, false).unwrap();
    remove("git-hook", &ctx).unwrap();
    assert!(!hook_path(&fx).exists());
}

#[test]
fn githook_script_quotes_the_path() {
    let s = script(Path::new("/opt/my \"odd\" $dir/preci"));
    assert!(s.contains("\\\"odd\\\""), "{s}");
    assert!(s.contains("\\$dir"), "{s}");
    let w = script(Path::new("C:\\Users\\a b\\preci.exe"));
    assert!(w.contains("C:/Users/a b/preci.exe"), "{w}");
}

#[test]
fn githook_respects_existing_manager() {
    let fx = fixture("empty");
    let cfg = tempfile::tempdir().unwrap();
    let ctx = ctx_for(&fx, cfg.path());
    fx.write("lefthook.yml", "pre-commit:\n  commands: {}\n");
    let before = fs::read(fx.dir.path().join("lefthook.yml")).unwrap();
    let part = GitHookPart::new();
    let advice = part.advice(&ctx).unwrap().expect("lefthook is detected");
    let text = advice.to_string();
    assert!(text.contains("lefthook"), "{text}");
    assert!(text.contains("hook git pre-push"), "{text}");
    assert!(text.contains("lefthook.yml"), "{text}");
    apply(&[&part], &ctx, false).unwrap();
    assert_eq!(
        fs::read(fx.dir.path().join("lefthook.yml")).unwrap(),
        before
    );
    assert!(!hook_path(&fx).exists(), "no hook file may be written");
}

#[test]
fn githook_respects_husky_hookspath_and_foreign_hooks() {
    let cfg = tempfile::tempdir().unwrap();

    let fx = fixture("empty");
    fs::create_dir_all(fx.dir.path().join(".husky")).unwrap();
    let a = GitHookPart::new()
        .advice(&ctx_for(&fx, cfg.path()))
        .unwrap()
        .unwrap();
    assert!(a.to_string().contains(".husky"), "{a}");

    let fx = fixture("empty");
    let st = Command::new("git")
        .arg("-C")
        .arg(fx.dir.path())
        .args(["config", "core.hooksPath", "custom-hooks"])
        .status()
        .unwrap();
    assert!(st.success());
    let a = GitHookPart::new()
        .advice(&ctx_for(&fx, cfg.path()))
        .unwrap()
        .unwrap();
    assert!(a.to_string().contains("custom-hooks"), "{a}");
    assert!(a.to_string().contains("core.hooksPath"), "{a}");

    let fx = fixture("empty");
    fs::create_dir_all(fx.repo.common_dir.join("hooks")).unwrap();
    fs::write(hook_path(&fx), "#!/bin/sh\necho mine\n").unwrap();
    let ctx = ctx_for(&fx, cfg.path());
    let part = GitHookPart::new();
    let a = part.advice(&ctx).unwrap().unwrap();
    assert!(a.to_string().contains("pre-push"), "{a}");
    apply(&[&part], &ctx, false).unwrap();
    assert_eq!(
        fs::read_to_string(hook_path(&fx)).unwrap(),
        "#!/bin/sh\necho mine\n"
    );
}

#[test]
fn githook_never_overwrites_a_non_utf8_or_unmarked_hook() {
    let cfg = tempfile::tempdir().unwrap();
    for bytes in [
        &b"#!/bin/sh\n# \xff\xfe not utf-8\necho mine\n"[..],
        // the marker on the wrong line does not make it ours
        &b"# preci-managed\necho mine\n"[..],
        &b"#!/bin/sh\n"[..],
    ] {
        let fx = fixture("empty");
        fs::create_dir_all(fx.repo.common_dir.join("hooks")).unwrap();
        fs::write(hook_path(&fx), bytes).unwrap();
        let ctx = ctx_for(&fx, cfg.path());
        let part = GitHookPart::new();
        assert!(part.advice(&ctx).unwrap().is_some());
        apply(&[&part], &ctx, false).unwrap();
        assert_eq!(fs::read(hook_path(&fx)).unwrap(), bytes);
    }
}

#[test]
fn githook_detects_every_lefthook_config_format() {
    let cfg = tempfile::tempdir().unwrap();
    for (name, needle) in [
        ("lefthook.toml", "[pre-push.commands.preci]"),
        (".lefthook.json", "\"pre-push\""),
        ("lefthook.yaml", "pre-push:"),
    ] {
        let fx = fixture("empty");
        fx.write(name, "");
        let a = GitHookPart::new()
            .advice(&ctx_for(&fx, cfg.path()))
            .unwrap()
            .unwrap();
        assert!(a.to_string().contains(needle), "{name}: {a}");
        assert!(a.to_string().contains(name), "{a}");
    }
}
