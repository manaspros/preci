//! The settings-backed parts (signoff, guard and flaky toggles) and the MCP-only part:
//! add, idempotence, `--dry-run`, and byte-for-byte removal.

use std::fs;
use std::path::PathBuf;

use preci_agents::mcp::McpPart;
use preci_agents::settings::{self, FlagOffPart, Settings};
use preci_agents::signoff::SignoffPart;
use preci_agents::{InstallCtx, Manifest, apply, remove, remove_with};

struct Env {
    _dir: tempfile::TempDir,
    ctx: InstallCtx,
    settings: PathBuf,
    codex_home: PathBuf,
}

fn env() -> Env {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let codex_home = home.join(".codex");
    fs::create_dir_all(&codex_home).unwrap();
    let config_dir = dir.path().join("cfg");
    Env {
        settings: settings::settings_path(&config_dir),
        ctx: InstallCtx {
            home,
            config_dir,
            preci_exe: dir.path().join("bin").join("preci.exe"),
            repo: None,
        },
        codex_home,
        _dir: dir,
    }
}

const SETTINGS: &str = "# my preci settings\n[other]\nkeep = 1   # this\n";

#[test]
fn defaults_are_guard_and_flaky_on_signoff_off() {
    let e = env();
    let s = settings::load(&e.ctx.config_dir);
    assert_eq!(
        s,
        Settings {
            guard: true,
            flaky: true,
            signoff: false,
            ci: false,
            stats: false,
            fix: false
        }
    );
}

#[test]
fn signoff_add_remove_is_byte_for_byte() {
    for original in [None, Some(SETTINGS)] {
        let e = env();
        if let Some(text) = original {
            fs::create_dir_all(e.settings.parent().unwrap()).unwrap();
            fs::write(&e.settings, text).unwrap();
        }
        let dry = apply(&[&SignoffPart], &e.ctx, true).unwrap();
        assert!(!dry.is_empty(), "a dry run shows what would be written");
        assert_eq!(
            fs::read(&e.settings).ok(),
            original.map(|t| t.as_bytes().to_vec())
        );
        assert!(
            Manifest::load(&e.ctx.config_dir)
                .unwrap()
                .entries
                .is_empty()
        );

        apply(&[&SignoffPart], &e.ctx, false).unwrap();
        assert!(settings::load(&e.ctx.config_dir).signoff);
        let once = fs::read(&e.settings).unwrap();
        // Idempotent: a second add changes nothing.
        apply(&[&SignoffPart], &e.ctx, false).unwrap();
        assert_eq!(fs::read(&e.settings).unwrap(), once);
        assert_eq!(
            Manifest::load(&e.ctx.config_dir)
                .unwrap()
                .entries
                .iter()
                .filter(|m| m.part == "signoff")
                .count(),
            1
        );

        remove("signoff", &e.ctx).unwrap();
        assert!(!settings::load(&e.ctx.config_dir).signoff);
        assert_eq!(
            fs::read(&e.settings).ok(),
            original.map(|t| t.as_bytes().to_vec())
        );
    }
}

#[test]
fn guard_and_flaky_off_then_on_is_byte_for_byte() {
    for (part, pick) in [
        (
            FlagOffPart::guard(),
            (|s: &Settings| s.guard) as fn(&Settings) -> bool,
        ),
        (FlagOffPart::flaky(), |s: &Settings| s.flaky),
    ] {
        for original in [None, Some(SETTINGS)] {
            let e = env();
            if let Some(text) = original {
                fs::create_dir_all(e.settings.parent().unwrap()).unwrap();
                fs::write(&e.settings, text).unwrap();
            }
            assert!(pick(&settings::load(&e.ctx.config_dir)), "on by default");

            apply(&[&part], &e.ctx, true).unwrap();
            assert!(pick(&settings::load(&e.ctx.config_dir)), "dry run is inert");

            apply(&[&part], &e.ctx, false).unwrap();
            assert!(!pick(&settings::load(&e.ctx.config_dir)));
            let once = fs::read(&e.settings).unwrap();
            apply(&[&part], &e.ctx, false).unwrap();
            assert_eq!(fs::read(&e.settings).unwrap(), once, "idempotent");

            // Turning it back on is the removal of the "off" entry.
            let dry = remove_with(part.name_str(), &e.ctx, true).unwrap();
            assert!(!dry.is_empty());
            assert!(
                !pick(&settings::load(&e.ctx.config_dir)),
                "dry run is inert"
            );
            remove(part.name_str(), &e.ctx).unwrap();
            assert!(pick(&settings::load(&e.ctx.config_dir)));
            assert_eq!(
                fs::read(&e.settings).ok(),
                original.map(|t| t.as_bytes().to_vec())
            );
        }
    }
}

#[test]
fn guard_and_flaky_toggles_are_independent() {
    let e = env();
    apply(&[&FlagOffPart::guard()], &e.ctx, false).unwrap();
    let s = settings::load(&e.ctx.config_dir);
    assert!(!s.guard && s.flaky);
    apply(&[&FlagOffPart::flaky()], &e.ctx, false).unwrap();
    remove(FlagOffPart::guard().name_str(), &e.ctx).unwrap();
    let s = settings::load(&e.ctx.config_dir);
    assert!(s.guard && !s.flaky);
}

#[test]
fn an_unreadable_settings_file_means_defaults_and_says_so() {
    let e = env();
    assert_eq!(settings::load_checked(&e.ctx.config_dir).1, None);
    fs::create_dir_all(e.settings.parent().unwrap()).unwrap();
    fs::write(&e.settings, "not = [valid").unwrap();
    assert_eq!(settings::load(&e.ctx.config_dir), Settings::default());
    let problem = settings::load_checked(&e.ctx.config_dir).1.unwrap();
    assert!(
        problem.contains("settings.toml") && problem.contains("preci doctor"),
        "{problem}"
    );
}

#[test]
fn short_sha_never_panics() {
    assert_eq!(preci_agents::signoff::short_sha("abc"), "abc");
    assert_eq!(
        preci_agents::signoff::short_sha("0123456789abcdef"),
        "0123456789"
    );
    assert_eq!(
        preci_agents::signoff::short_sha("ééééééééééééé"),
        "éééééééééé"
    );
}

fn stub_claude(dir: &std::path::Path) -> PathBuf {
    #[cfg(windows)]
    {
        let path = dir.join("claude.cmd");
        fs::write(
            &path,
            "@echo off\r\necho %* >> \"%~dp0claude-calls.txt\"\r\n",
        )
        .unwrap();
        path
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join("claude");
        fs::write(
            &path,
            "#!/bin/sh\necho \"$@\" >> \"$(dirname \"$0\")/claude-calls.txt\"\n",
        )
        .unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        path
    }
}

#[test]
fn mcp_registers_in_codex_only_and_removes_exactly() {
    let e = env();
    let config = e.codex_home.join("config.toml");
    let original = "model = \"gpt-5\"\n\n[mcp_servers.other]\ncommand = \"npx\"\n";
    fs::write(&config, original).unwrap();
    let part = McpPart::none().with_codex(Some(e.codex_home.clone()));

    let dry = apply(&[&part], &e.ctx, true).unwrap();
    assert!(dry.iter().any(|d| d.diff.contains("mcp_servers.preci")));
    assert_eq!(fs::read_to_string(&config).unwrap(), original);

    apply(&[&part], &e.ctx, false).unwrap();
    let after = fs::read_to_string(&config).unwrap();
    assert!(after.contains("[mcp_servers.preci]") && after.contains("args = [\"mcp\"]"));
    // MCP only: no hooks file.
    assert!(!e.codex_home.join("hooks.json").exists());
    apply(&[&part], &e.ctx, false).unwrap();
    assert_eq!(fs::read_to_string(&config).unwrap(), after, "idempotent");

    remove("mcp", &e.ctx).unwrap();
    assert_eq!(fs::read_to_string(&config).unwrap(), original);
}

#[test]
fn mcp_registers_in_claude_through_its_cli_without_hooks() {
    let e = env();
    let bin = e._dir.path().join("bin");
    fs::create_dir_all(&bin).unwrap();
    let claude = stub_claude(&bin);
    let part = McpPart::none().with_claude(claude.to_string_lossy());

    let dry = apply(&[&part], &e.ctx, true).unwrap();
    assert!(dry[0].diff.contains("mcp add"), "{}", dry[0].diff);
    assert!(
        !bin.join("claude-calls.txt").exists(),
        "dry run runs nothing"
    );

    apply(&[&part], &e.ctx, false).unwrap();
    let calls = fs::read_to_string(bin.join("claude-calls.txt")).unwrap();
    assert!(
        calls.contains("mcp add") && calls.contains("preci"),
        "{calls}"
    );
    assert!(!e.ctx.home.join(".claude").join("settings.json").exists());

    remove("mcp", &e.ctx).unwrap();
    let calls = fs::read_to_string(bin.join("claude-calls.txt")).unwrap();
    assert!(calls.contains("mcp remove preci"), "{calls}");
}

#[test]
fn mcp_with_no_cli_installed_plans_nothing() {
    let e = env();
    let part = McpPart::none();
    assert!(part.targets().is_empty());
    assert!(apply(&[&part], &e.ctx, false).unwrap().is_empty());
}

// ---------------------------------------------------------------------------------------------
// `mcp` shares its registration with `claude` and `codex`, whichever is installed first.

fn snapshot(e: &Env, bin: &std::path::Path) -> Vec<(PathBuf, Option<Vec<u8>>)> {
    [
        e.codex_home.join("config.toml"),
        e.codex_home.join("hooks.json"),
        e.ctx.home.join(".claude").join("settings.json"),
        e.ctx
            .home
            .join(".claude")
            .join("skills")
            .join("preci")
            .join("SKILL.md"),
        bin.join("claude-calls.txt"),
    ]
    .into_iter()
    .map(|p| {
        let bytes = fs::read(&p).ok();
        (p, bytes)
    })
    .collect()
}

fn calls(bin: &std::path::Path) -> Vec<String> {
    fs::read_to_string(bin.join("claude-calls.txt"))
        .unwrap_or_default()
        .lines()
        .map(|l| l.trim().to_string())
        .collect()
}

#[test]
fn mcp_and_agent_parts_share_one_registration_in_either_order() {
    use preci_agents::claude::ClaudePart;
    use preci_agents::codex::CodexPart;

    for mcp_first in [true, false] {
        for remove_mcp_first in [true, false] {
            let e = env();
            let bin = e._dir.path().join("bin");
            fs::create_dir_all(&bin).unwrap();
            let claude = stub_claude(&bin);
            let prog = claude.to_string_lossy().into_owned();
            fs::write(e.codex_home.join("config.toml"), "model = \"x\"\n").unwrap();
            fs::create_dir_all(e.ctx.home.join(".claude")).unwrap();
            fs::write(
                e.ctx.home.join(".claude").join("settings.json"),
                "{\n  \"a\": 1\n}\n",
            )
            .unwrap();
            let start = snapshot(&e, &bin);

            let mcp = McpPart::none()
                .with_claude(prog.clone())
                .with_codex(Some(e.codex_home.clone()));
            let claude_part = ClaudePart::with_cli(prog.clone());
            let codex_part = CodexPart::new()
                .with_codex_home(&e.codex_home)
                .windows(false);
            let install_mcp = || {
                apply(&[&mcp], &e.ctx, false).unwrap();
            };
            let install_agents = || {
                apply(&[&claude_part, &codex_part], &e.ctx, false).unwrap();
            };
            if mcp_first {
                install_mcp();
                install_agents();
            } else {
                install_agents();
                install_mcp();
            }
            let adds = calls(&bin).iter().filter(|c| c.contains("mcp add")).count();
            assert_eq!(
                adds,
                1,
                "{mcp_first}: registered once, not twice: {:?}",
                calls(&bin)
            );
            let toml = fs::read_to_string(e.codex_home.join("config.toml")).unwrap();
            assert_eq!(toml.matches("[mcp_servers.preci]").count(), 1, "{toml}");

            // Removing one owner keeps the registration for the other.
            let (first, second): (&[&str], &[&str]) = if remove_mcp_first {
                (&["mcp"], &["claude", "codex"])
            } else {
                (&["claude", "codex"], &["mcp"])
            };
            for part in first {
                remove(part, &e.ctx).unwrap();
            }
            assert!(
                calls(&bin).iter().all(|c| !c.contains("mcp remove")),
                "still needed: {:?}",
                calls(&bin)
            );
            let toml = fs::read_to_string(e.codex_home.join("config.toml")).unwrap();
            assert!(
                toml.contains("[mcp_servers.preci]"),
                "still registered in Codex: {toml}"
            );
            for part in second {
                remove(part, &e.ctx).unwrap();
            }
            let removes = calls(&bin)
                .iter()
                .filter(|c| c.contains("mcp remove"))
                .count();
            assert_eq!(
                removes,
                1,
                "unregistered once, at the end: {:?}",
                calls(&bin)
            );

            let now = snapshot(&e, &bin);
            for ((path, before), (_, after)) in start.iter().zip(&now) {
                if path.ends_with("claude-calls.txt") {
                    continue;
                }
                assert_eq!(
                    before,
                    after,
                    "{} differs (mcp_first={mcp_first})",
                    path.display()
                );
            }
        }
    }
}
