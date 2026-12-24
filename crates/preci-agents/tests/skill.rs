//! The part `skill`: one file in the folder that many agents share.

use std::fs;
use std::path::PathBuf;

use preci_agents::claude::{ClaudePart, SKILL};
use preci_agents::skill::{AGENTS_MD, SkillPart};
use preci_agents::{ApplyOpts, EditKind, InstallCtx, Part, apply, apply_with, remove};

fn world() -> (tempfile::TempDir, InstallCtx, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let ctx = InstallCtx {
        home: dir.path().join("home"),
        config_dir: dir.path().join("config"),
        preci_exe: PathBuf::from("/opt/preci/preci"),
        repo: None,
    };
    fs::create_dir_all(&ctx.home).unwrap();
    let file = ctx.home.join(".agents/skills/preci/SKILL.md");
    (dir, ctx, file)
}

#[test]
fn it_writes_the_skill_and_takes_it_away_with_its_folders() {
    let (_dir, ctx, file) = world();
    for _ in 0..2 {
        apply(&[&SkillPart], &ctx, false).unwrap();
    }
    assert_eq!(fs::read_to_string(&file).unwrap(), SKILL);
    remove("skill", &ctx).unwrap();
    assert!(!ctx.home.join(".agents").exists());
}

#[test]
fn the_skills_of_others_stay() {
    let (_dir, ctx, file) = world();
    let other = ctx.home.join(".agents/skills/other/SKILL.md");
    fs::create_dir_all(other.parent().unwrap()).unwrap();
    fs::write(&other, "other").unwrap();
    apply(&[&SkillPart], &ctx, false).unwrap();
    remove("skill", &ctx).unwrap();
    assert!(!file.exists());
    assert_eq!(fs::read_to_string(&other).unwrap(), "other");
}

#[test]
fn a_file_that_preci_did_not_write_is_never_replaced() {
    for keep_changed in [false, true] {
        let (_dir, ctx, file) = world();
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, "my own").unwrap();
        let opts = ApplyOpts {
            dry_run: false,
            keep_changed,
        };
        let said = apply_with(&[&SkillPart], &ctx, opts)
            .unwrap_err()
            .to_string();
        assert!(said.ends_with("then run `preci add skill`."), "{said}");
        assert_eq!(fs::read_to_string(&file).unwrap(), "my own");
        assert!(remove("skill", &ctx).is_err());
        assert_eq!(fs::read_to_string(&file).unwrap(), "my own");
    }
}

/// OpenCode and others read both folders.
#[test]
fn the_skill_of_claude_code_says_the_same() {
    let (_dir, ctx, _) = world();
    let text = |part: &dyn Part| {
        let edits = part.plan(&ctx).unwrap();
        edits.into_iter().find_map(|e| match e.kind {
            EditKind::WriteFile { contents } => Some(contents),
            _ => None,
        })
    };
    let shared = text(&SkillPart);
    assert!(shared.is_some());
    assert_eq!(shared, text(&ClaudePart::new(false).mcp(false)));
}

/// The skill is for every agent, so it must not send one to a tool that only Claude Code has.
#[test]
fn the_texts_are_for_any_agent() {
    for text in [SKILL, AGENTS_MD] {
        assert!(!text.contains("Claude"), "{text}");
        assert!(text.contains("preci run --agent"));
        assert!(text.contains("preci wait"), "{text}");
    }
    assert!(AGENTS_MD.lines().count() < 8);
}

#[test]
fn folders_that_were_there_before_stay() {
    for depth in [".agents", ".agents/skills", ".agents/skills/preci"] {
        let (_dir, ctx, file) = world();
        let mine = ctx.home.join(depth);
        fs::create_dir_all(&mine).unwrap();
        for _ in 0..2 {
            apply(&[&SkillPart], &ctx, false).unwrap();
        }
        remove("skill", &ctx).unwrap();
        assert!(!file.exists());
        assert!(mine.is_dir(), "{depth}");
        assert_eq!(fs::read_dir(&mine).unwrap().count(), 0, "{depth}");
    }
}

/// A folder that leads to another one. `None` where this user may not make one.
fn link(from: &std::path::Path, to: &std::path::Path) -> Option<()> {
    fs::create_dir_all(from.parent().unwrap()).unwrap();
    fs::create_dir_all(to).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(to, from).unwrap();
    #[cfg(windows)]
    {
        // A junction needs no rights.
        let done = std::process::Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .args([from, to].map(|p| p.to_string_lossy().replace('/', "\\")))
            .output();
        assert!(done.is_ok_and(|out| out.status.success()));
    }
    from.is_dir().then_some(())
}

#[test]
fn a_file_that_two_parts_share_through_a_link_stays_for_the_other() {
    let claude = ClaudePart::new(false).mcp(false);
    let parts: [(&str, &dyn Part); 2] = [("claude", &claude), ("skill", &SkillPart)];
    for (first, second) in [(0, 1), (1, 0)] {
        let (_dir, ctx, file) = world();
        let theirs = ctx.home.join(".claude/skills");
        link(&theirs, &ctx.home.join(".agents/skills")).unwrap();
        for (_, part) in parts {
            apply(&[part], &ctx, false).unwrap();
        }
        remove(parts[first].0, &ctx).unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), SKILL);
        remove(parts[second].0, &ctx).unwrap();
        assert!(!file.exists());
        assert!(!file.parent().unwrap().exists(), "preci made this folder");
        assert!(theirs.is_dir(), "the link is the user's");
    }
}

/// The folders that preci made go with the last part, also when a link leads to them.
#[test]
fn no_folder_of_precis_stays_behind_a_link() {
    let claude = ClaudePart::new(false).mcp(false);
    for at in ["skills", "skills/preci"] {
        for order in [["claude", "skill"], ["skill", "claude"]] {
            let (_dir, ctx, file) = world();
            apply(&[&SkillPart], &ctx, false).unwrap();
            let (agents, theirs) = (ctx.home.join(".agents"), ctx.home.join(".claude"));
            link(&theirs.join(at), &agents.join(at)).unwrap();
            apply(&[&claude], &ctx, false).unwrap();
            remove(order[0], &ctx).unwrap();
            assert_eq!(fs::read_to_string(&file).unwrap(), SKILL);
            remove(order[1], &ctx).unwrap();
            assert!(!agents.exists(), "{at}, {order:?}");
            assert!(theirs.is_dir(), "{at}, {order:?}");
        }
    }
}
