//! What preci can't prove it wrote stays, and preci says so. All homes are temporary folders, and
//! no program is started.

use std::fs;
use std::path::PathBuf;

use preci_agents::codex::CodexPart;
use preci_agents::cursor::CursorPart;
use preci_agents::githook::{GitHookPart, script};
use preci_agents::{
    ApplyOpts, Changes, Error, InstallCtx, Part, RemoveOpts, apply_with, remove_in,
};
use preci_testkit::fixture;

struct World {
    dir: tempfile::TempDir,
    ctx: InstallCtx,
}

impl World {
    fn new() -> World {
        let dir = tempfile::tempdir().unwrap();
        let ctx = InstallCtx {
            home: dir.path().join("home"),
            config_dir: dir.path().join("config"),
            preci_exe: PathBuf::from("/opt/preci/preci"),
            repo: None,
        };
        World { dir, ctx }
    }

    fn codex(&self) -> CodexPart {
        let part = CodexPart::new().with_codex_home(self.ctx.home.join(".codex"));
        part.windows(false)
    }

    fn cursor(&self) -> CursorPart {
        let part = CursorPart::new().with_cursor_home(self.ctx.home.join(".cursor"));
        part.windows(false)
    }

    fn write(&self, name: &str, text: &str) -> PathBuf {
        let file = self.ctx.home.join(name);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, text).unwrap();
        file
    }

    fn add(&self, part: &dyn Part) -> Changes {
        apply_with(&[part], &self.ctx, ApplyOpts::default()).unwrap()
    }

    fn remove(&self, part: &dyn Part) -> Result<Changes, Error> {
        let opts = RemoveOpts {
            planned: part.plan(&self.ctx).unwrap(),
            ..RemoveOpts::default()
        };
        remove_in(part.name(), &self.ctx, &opts)
    }
}

#[test]
fn a_command_that_also_runs_preci_is_named() {
    let w = World::new();
    let line = "/home/me/log-it.sh && /opt/preci/preci hook cursor before-shell-execution";
    let text =
        serde_json::json!({"version": 1, "hooks": {"beforeShellExecution": [{"command": line}]}});
    let text = format!("{text}\n");
    let file = w.write(".cursor/hooks.json", &text);
    // Nothing of preci's own is there.
    let said = w.remove(&w.cursor()).unwrap_err().to_string();
    assert!(said.contains(line) && said.contains("hooks.json"), "{said}");
    assert_eq!(fs::read_to_string(&file).unwrap(), text);

    let notes = w.add(&w.cursor()).notes;
    assert!(notes.len() == 1 && notes[0].contains(line), "{notes:?}");
    w.remove(&w.cursor()).unwrap();
    assert_eq!(fs::read_to_string(&file).unwrap(), text);
    // preci's own hook is not taken for one of others.
    let w = World::new();
    assert_eq!(w.add(&w.cursor()).notes, Vec::<String>::new());
    assert_eq!(w.add(&w.codex()).notes, Vec::<String>::new());
}

#[test]
fn a_line_in_the_git_hook_stays_when_preci_moves_and_when_it_goes() {
    let fx = fixture("empty");
    let mut w = World::new();
    w.ctx.repo = Some(fx.repo.clone());
    let file = fx.repo.common_dir.join("hooks").join("pre-push");
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    let with_line =
        |exe: &str| script(exe.as_ref()).replace("exec ", "./my-own-check.sh || exit 1\nexec ");
    fs::write(&file, with_line("/old/preci")).unwrap();
    let read = || fs::read_to_string(&file).unwrap();
    for _ in 0..2 {
        let notes = w.add(&GitHookPart::new()).notes;
        assert_eq!(read(), with_line("/opt/preci/preci"));
        assert!(notes[0].contains("pre-push"), "{notes:?}");
    }
    let notes = w.remove(&GitHookPart::new()).unwrap().notes;
    assert!(read().contains("my-own-check"));
    assert!(notes[0].contains("still runs preci"), "{notes:?}");
}

#[test]
fn a_variable_on_a_server_that_goes_is_kept_and_named_without_its_value() {
    let w = World::new();
    let theirs = "[mcp_servers.preci]\ncommand = \"/opt/preci/preci\"\nargs = [\"mcp\"]\nenv = { LEVEL = \"secret-value\" }\n";
    let file = w.write(".codex/config.toml", theirs);
    assert_eq!(w.add(&w.codex()).notes, Vec::<String>::new());
    let notes = w.remove(&w.codex()).unwrap().notes;
    assert!(
        !fs::read_to_string(file)
            .unwrap_or_default()
            .contains("preci")
    );
    assert!(notes.len() == 1 && notes[0].contains("(env)"), "{notes:?}");
    assert!(!notes[0].contains("secret-value"), "{notes:?}");
    let kept = fs::read_dir(w.dir.path().join("config/preci/replaced")).unwrap();
    let kept: Vec<_> = kept
        .map(|e| fs::read_to_string(e.unwrap().path()).unwrap())
        .collect();
    assert!(
        kept.len() == 1 && kept[0].contains("secret-value"),
        "{kept:?}"
    );
}
