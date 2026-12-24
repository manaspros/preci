use std::fs;
use std::path::{Path, PathBuf};

use preci_agents::{Edit, EditKind, InstallCtx, Manifest, Part, Result, apply, remove};
use serde_json::json;
use tempfile::TempDir;

struct Fixture {
    _tmp: TempDir,
    ctx: InstallCtx,
    settings: PathBuf,
}

fn fixture() -> Fixture {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let config_dir = tmp.path().join("config");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&config_dir).unwrap();
    let settings = home.join(".claude").join("settings.json");
    let ctx = InstallCtx {
        home,
        config_dir,
        preci_exe: PathBuf::from("preci"),
        repo: None,
    };
    Fixture {
        _tmp: tmp,
        ctx,
        settings,
    }
}

/// A fake agent part that adds one hook entry to a JSON settings file.
struct FakePart {
    file: PathBuf,
}

impl Part for FakePart {
    fn name(&self) -> &'static str {
        "fake"
    }
    fn describe(&self) -> &'static str {
        "Adds a fake hook to the fake agent's settings."
    }
    fn detect(&self) -> bool {
        true
    }
    fn plan(&self, _ctx: &InstallCtx) -> Result<Vec<Edit>> {
        Ok(vec![Edit {
            file: self.file.clone(),
            kind: EditKind::JsonInsert {
                pointer: "/hooks/PreToolUse/-".into(),
                value: json!({"matcher": "Bash", "hooks": [{"type": "command", "command": "preci hook"}]}),
            },
            preci_id: "fake.pretooluse".into(),
        }])
    }
}

const ORIGINAL: &str = "{\n    \"theme\": \"dark\",\n    \"hooks\": {\n        \"PreToolUse\": [\n            {\"matcher\": \"Edit\", \"hooks\": []}\n        ]\n    }\n}\n";

fn write(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

fn count_preci_entries(path: &Path) -> usize {
    let v: serde_json::Value = serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap();
    v["hooks"]["PreToolUse"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["matcher"] == "Bash")
        .count()
}

#[test]
fn apply_twice_is_idempotent() {
    let f = fixture();
    write(&f.settings, ORIGINAL);
    let part = FakePart {
        file: f.settings.clone(),
    };
    apply(&[&part], &f.ctx, false).unwrap();
    apply(&[&part], &f.ctx, false).unwrap();
    assert_eq!(count_preci_entries(&f.settings), 1);
    let manifest = Manifest::load(&f.ctx.config_dir).unwrap();
    assert_eq!(manifest.entries.len(), 1);
    // The original-bytes backup is still the pristine file after two applies.
    remove("fake", &f.ctx).unwrap();
    assert_eq!(fs::read_to_string(&f.settings).unwrap(), ORIGINAL);
}

#[test]
fn remove_restores_bytes() {
    let f = fixture();
    write(&f.settings, ORIGINAL);
    let part = FakePart {
        file: f.settings.clone(),
    };
    let before = fs::read(&f.settings).unwrap();
    apply(&[&part], &f.ctx, false).unwrap();
    assert_ne!(fs::read(&f.settings).unwrap(), before);
    // Indentation of the user's file (4 spaces) is kept by the edit.
    assert!(
        fs::read_to_string(&f.settings)
            .unwrap()
            .contains("\n        \"PreToolUse\"")
    );
    remove("fake", &f.ctx).unwrap();
    assert_eq!(fs::read(&f.settings).unwrap(), before);
}

#[test]
fn remove_surgical_after_user_edit() {
    let f = fixture();
    write(&f.settings, ORIGINAL);
    let part = FakePart {
        file: f.settings.clone(),
    };
    apply(&[&part], &f.ctx, false).unwrap();
    // The user adds a key after preci installed.
    let mut v: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&f.settings).unwrap()).unwrap();
    v["model"] = json!("opus");
    fs::write(&f.settings, serde_json::to_string_pretty(&v).unwrap()).unwrap();

    remove("fake", &f.ctx).unwrap();

    let after: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&f.settings).unwrap()).unwrap();
    assert_eq!(after["model"], "opus");
    assert_eq!(after["theme"], "dark");
    assert_eq!(count_preci_entries_or_zero(&after), 0);
    // The user's own PreToolUse entry survives.
    assert_eq!(after["hooks"]["PreToolUse"].as_array().unwrap().len(), 1);
}

fn count_preci_entries_or_zero(v: &serde_json::Value) -> usize {
    v["hooks"]["PreToolUse"]
        .as_array()
        .map(|a| a.iter().filter(|e| e["matcher"] == "Bash").count())
        .unwrap_or(0)
}

#[test]
fn dry_run_writes_nothing() {
    let f = fixture();
    write(&f.settings, ORIGINAL);
    let part = FakePart {
        file: f.settings.clone(),
    };
    let diffs = apply(&[&part], &f.ctx, true).unwrap();
    assert_eq!(diffs.len(), 1);
    assert_eq!(diffs[0].path, f.settings);
    assert!(diffs[0].diff.contains("preci hook"), "{}", diffs[0].diff);
    assert_eq!(fs::read_to_string(&f.settings).unwrap(), ORIGINAL);
    assert!(
        !f.ctx
            .config_dir
            .join("preci")
            .join("installed.json")
            .exists()
    );
    assert!(!f.ctx.config_dir.join("preci").join("backups").exists());
}

#[test]
fn missing_file_created_and_deleted_on_remove() {
    let f = fixture();
    assert!(!f.settings.exists());
    let part = FakePart {
        file: f.settings.clone(),
    };
    apply(&[&part], &f.ctx, false).unwrap();
    assert!(f.settings.exists());
    assert_eq!(count_preci_entries(&f.settings), 1);
    remove("fake", &f.ctx).unwrap();
    assert!(!f.settings.exists());
}

#[test]
fn missing_file_deleted_even_after_user_edit_leaves_only_empty() {
    // The user edits the new file, then preci is removed: their key stays.
    let f = fixture();
    let part = FakePart {
        file: f.settings.clone(),
    };
    apply(&[&part], &f.ctx, false).unwrap();
    let mut v: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&f.settings).unwrap()).unwrap();
    v["model"] = json!("opus");
    fs::write(&f.settings, serde_json::to_string(&v).unwrap()).unwrap();
    remove("fake", &f.ctx).unwrap();
    let after: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&f.settings).unwrap()).unwrap();
    assert_eq!(after, json!({"model": "opus"}));
}

#[test]
fn compact_json_without_trailing_newline_roundtrips() {
    let f = fixture();
    let original = "{\"theme\":\"dark\"}";
    write(&f.settings, original);
    let part = FakePart {
        file: f.settings.clone(),
    };
    apply(&[&part], &f.ctx, false).unwrap();
    let text = fs::read_to_string(&f.settings).unwrap();
    assert!(!text.contains('\n'), "compact file stays compact: {text}");
    assert!(!text.ends_with('\n'));
    remove("fake", &f.ctx).unwrap();
    assert_eq!(fs::read_to_string(&f.settings).unwrap(), original);
}

struct TomlPart {
    file: PathBuf,
}

impl Part for TomlPart {
    fn name(&self) -> &'static str {
        "faketoml"
    }
    fn describe(&self) -> &'static str {
        "Registers preci as an MCP server in the fake agent's TOML config."
    }
    fn detect(&self) -> bool {
        true
    }
    fn plan(&self, _ctx: &InstallCtx) -> Result<Vec<Edit>> {
        let mut table = toml_edit::Table::new();
        table["command"] = toml_edit::value("preci");
        table["args"] = toml_edit::value(toml_edit::Array::from_iter(["mcp"]));
        Ok(vec![Edit {
            file: self.file.clone(),
            kind: EditKind::TomlInsert {
                table: "mcp_servers.preci".into(),
                value: toml_edit::Item::Table(table),
            },
            preci_id: "faketoml.mcp".into(),
        }])
    }
}

#[test]
fn toml_edit_is_idempotent_and_reversible() {
    let f = fixture();
    let file = f.ctx.home.join(".codex").join("config.toml");
    let original =
        "# my codex config\nmodel = \"o3\"   # keep me\n\n[profiles.fast]\neffort = \"low\"\n";
    write(&file, original);
    let part = TomlPart { file: file.clone() };
    apply(&[&part], &f.ctx, false).unwrap();
    apply(&[&part], &f.ctx, false).unwrap();
    let text = fs::read_to_string(&file).unwrap();
    assert_eq!(text.matches("[mcp_servers.preci]").count(), 1, "{text}");
    assert!(text.contains("# keep me"), "comments survive: {text}");

    // User adds a top-level line, forcing the surgical path.
    fs::write(&file, format!("extra = 1\n{text}")).unwrap();
    remove("faketoml", &f.ctx).unwrap();
    let after = fs::read_to_string(&file).unwrap();
    assert!(!after.contains("mcp_servers"), "{after}");
    assert!(
        after.contains("# keep me") && after.contains("extra = 1"),
        "{after}"
    );

    // And the byte-exact path.
    let f2 = fixture();
    let file2 = f2.ctx.home.join("config.toml");
    write(&file2, original);
    let part2 = TomlPart {
        file: file2.clone(),
    };
    apply(&[&part2], &f2.ctx, false).unwrap();
    remove("faketoml", &f2.ctx).unwrap();
    assert_eq!(fs::read_to_string(&file2).unwrap(), original);
}

struct WritePart {
    file: PathBuf,
}

impl Part for WritePart {
    fn name(&self) -> &'static str {
        "writer"
    }
    fn describe(&self) -> &'static str {
        "Writes a rules file."
    }
    fn detect(&self) -> bool {
        true
    }
    fn plan(&self, _ctx: &InstallCtx) -> Result<Vec<Edit>> {
        Ok(vec![Edit {
            file: self.file.clone(),
            kind: EditKind::WriteFile {
                contents: "run preci before pushing\n".into(),
            },
            preci_id: "writer.rules".into(),
        }])
    }
}

#[test]
fn write_file_overwrites_then_restores_original() {
    let f = fixture();
    let file = f.ctx.home.join("RULES.md");
    write(&file, "old rules\n");
    let part = WritePart { file: file.clone() };
    apply(&[&part], &f.ctx, false).unwrap();
    assert_eq!(
        fs::read_to_string(&file).unwrap(),
        "run preci before pushing\n"
    );
    apply(&[&part], &f.ctx, false).unwrap();
    remove("writer", &f.ctx).unwrap();
    assert_eq!(fs::read_to_string(&file).unwrap(), "old rules\n");
}

struct CommandPart {
    tool: String,
    marker: PathBuf,
    source: PathBuf,
}

impl Part for CommandPart {
    fn name(&self) -> &'static str {
        "cmd"
    }
    fn describe(&self) -> &'static str {
        "Registers preci through the agent's own CLI."
    }
    fn detect(&self) -> bool {
        true
    }
    fn plan(&self, _ctx: &InstallCtx) -> Result<Vec<Edit>> {
        let path = self.marker.to_string_lossy().to_string();
        Ok(vec![Edit {
            file: self.marker.clone(),
            kind: EditKind::Command {
                argv: vec![
                    self.tool.clone(),
                    "--write-file".into(),
                    path.clone(),
                    "--from".into(),
                    self.source.to_string_lossy().to_string(),
                ],
                undo: vec![
                    self.tool.clone(),
                    "--write-file".into(),
                    format!("{path}.undone"),
                    "--from".into(),
                    self.source.to_string_lossy().to_string(),
                ],
            },
            preci_id: "cmd.add".into(),
        }])
    }
}

#[test]
fn command_edit_runs_on_apply_undo_on_remove_and_never_on_dry_run() {
    let f = fixture();
    let marker = f.ctx.home.join("added.txt");
    let source = f.ctx.home.join("source.txt");
    write(&source, "hello");
    let part = CommandPart {
        tool: preci_testkit::fake_tool_path()
            .to_string_lossy()
            .to_string(),
        marker: marker.clone(),
        source,
    };
    let diffs = apply(&[&part], &f.ctx, true).unwrap();
    assert_eq!(diffs.len(), 1);
    assert!(!marker.exists(), "dry run must not execute commands");

    apply(&[&part], &f.ctx, false).unwrap();
    assert!(marker.exists());
    let undone = PathBuf::from(format!("{}.undone", marker.display()));
    assert!(!undone.exists());
    remove("cmd", &f.ctx).unwrap();
    assert!(undone.exists(), "undo argv ran on remove");
    assert!(
        Manifest::load(&f.ctx.config_dir)
            .unwrap()
            .entries
            .is_empty()
    );
}

// ---------------------------------------------------------------------------------------------
// Fix round 1: several parts per file, scope of replacement, data safety, Windows shims.

/// A part with one JSON insert; several of these can share a file.
struct JsonPart {
    name: &'static str,
    file: PathBuf,
    pointer: &'static str,
    marker: &'static str,
}

impl Part for JsonPart {
    fn name(&self) -> &'static str {
        self.name
    }
    fn describe(&self) -> &'static str {
        "Adds one hook."
    }
    fn detect(&self) -> bool {
        true
    }
    fn plan(&self, _ctx: &InstallCtx) -> Result<Vec<Edit>> {
        Ok(vec![Edit {
            file: self.file.clone(),
            kind: EditKind::JsonInsert {
                pointer: self.pointer.into(),
                value: json!({"matcher": self.marker, "hooks": [{"type": "command", "command": "preci hook"}]}),
            },
            preci_id: format!("{}.hook", self.name),
        }])
    }
}

fn pre_and_stop(file: &Path) -> (JsonPart, JsonPart) {
    (
        JsonPart {
            name: "pre",
            file: file.to_path_buf(),
            pointer: "/hooks/PreToolUse/-",
            marker: "Bash",
        },
        JsonPart {
            name: "stop",
            file: file.to_path_buf(),
            pointer: "/hooks/Stop/-",
            marker: "Stop",
        },
    )
}

fn read_json(path: &Path) -> serde_json::Value {
    serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap()
}

fn has_hook(path: &Path, event: &str, marker: &str) -> bool {
    read_json(path)["hooks"][event]
        .as_array()
        .is_some_and(|a| a.iter().any(|e| e["matcher"] == marker))
}

#[test]
fn two_parts_one_file_remove_in_apply_order() {
    let f = fixture();
    write(&f.settings, ORIGINAL);
    let (a, b) = pre_and_stop(&f.settings);
    apply(&[&a], &f.ctx, false).unwrap();
    apply(&[&b], &f.ctx, false).unwrap();
    assert!(has_hook(&f.settings, "PreToolUse", "Bash"));
    assert!(has_hook(&f.settings, "Stop", "Stop"));

    remove("pre", &f.ctx).unwrap();
    assert!(!has_hook(&f.settings, "PreToolUse", "Bash"));
    assert!(
        has_hook(&f.settings, "Stop", "Stop"),
        "the other part's entry stays"
    );
    // The user's own PreToolUse entry is untouched.
    assert!(has_hook(&f.settings, "PreToolUse", "Edit"));

    remove("stop", &f.ctx).unwrap();
    assert_eq!(fs::read_to_string(&f.settings).unwrap(), ORIGINAL);
}

#[test]
fn two_parts_one_file_remove_in_reverse_order() {
    let f = fixture();
    write(&f.settings, ORIGINAL);
    let (a, b) = pre_and_stop(&f.settings);
    apply(&[&a], &f.ctx, false).unwrap();
    apply(&[&b], &f.ctx, false).unwrap();

    remove("stop", &f.ctx).unwrap();
    assert!(!has_hook(&f.settings, "Stop", "Stop"));
    assert!(has_hook(&f.settings, "PreToolUse", "Bash"));

    remove("pre", &f.ctx).unwrap();
    assert_eq!(fs::read_to_string(&f.settings).unwrap(), ORIGINAL);
}

#[test]
fn two_parts_one_file_applied_together_then_user_edit_then_remove_one() {
    let f = fixture();
    write(&f.settings, ORIGINAL);
    let (a, b) = pre_and_stop(&f.settings);
    apply(&[&a, &b], &f.ctx, false).unwrap();
    let mut v = read_json(&f.settings);
    v["model"] = json!("opus");
    fs::write(&f.settings, serde_json::to_string_pretty(&v).unwrap()).unwrap();

    remove("pre", &f.ctx).unwrap();
    let after = read_json(&f.settings);
    assert_eq!(after["model"], "opus", "the user's edit stays");
    assert!(!has_hook(&f.settings, "PreToolUse", "Bash"));
    assert!(has_hook(&f.settings, "Stop", "Stop"));

    remove("stop", &f.ctx).unwrap();
    let after = read_json(&f.settings);
    assert_eq!(after["model"], "opus");
    assert!(after["hooks"].get("Stop").is_none());
}

#[test]
fn two_parts_in_a_missing_file_delete_it_only_when_both_are_gone() {
    let f = fixture();
    let (a, b) = pre_and_stop(&f.settings);
    apply(&[&a, &b], &f.ctx, false).unwrap();
    remove("pre", &f.ctx).unwrap();
    assert!(f.settings.exists(), "the other part still needs the file");
    assert!(has_hook(&f.settings, "Stop", "Stop"));
    remove("stop", &f.ctx).unwrap();
    assert!(!f.settings.exists());
}

#[test]
fn reapplying_one_part_leaves_the_other_alone() {
    let f = fixture();
    write(&f.settings, ORIGINAL);
    let (a, b) = pre_and_stop(&f.settings);
    apply(&[&a, &b], &f.ctx, false).unwrap();
    apply(&[&a], &f.ctx, false).unwrap();
    assert!(has_hook(&f.settings, "Stop", "Stop"));
    assert_eq!(Manifest::load(&f.ctx.config_dir).unwrap().entries.len(), 2);
    remove("pre", &f.ctx).unwrap();
    remove("stop", &f.ctx).unwrap();
    assert_eq!(fs::read_to_string(&f.settings).unwrap(), ORIGINAL);
}

#[test]
fn write_file_with_identical_contents_never_deletes_the_users_file() {
    let f = fixture();
    let file = f.ctx.home.join("RULES.md");
    write(&file, "run preci before pushing\n");
    let part = WritePart { file: file.clone() };
    apply(&[&part], &f.ctx, false).unwrap();
    remove("writer", &f.ctx).unwrap();
    assert_eq!(
        fs::read_to_string(&file).unwrap(),
        "run preci before pushing\n"
    );
}

#[test]
fn write_file_with_identical_contents_survives_a_lost_backup() {
    let f = fixture();
    let file = f.ctx.home.join("RULES.md");
    write(&file, "run preci before pushing\n");
    let part = WritePart { file: file.clone() };
    apply(&[&part], &f.ctx, false).unwrap();
    // Simulate the backup store being cleaned up by hand.
    let backups = f.ctx.config_dir.join("preci").join("backups");
    for entry in fs::read_dir(&backups).unwrap() {
        fs::remove_file(entry.unwrap().path()).unwrap();
    }
    remove("writer", &f.ctx).unwrap();
    assert!(file.exists(), "a file preci cannot restore is left alone");
}

/// Plans one JSON edit in a file chosen per instance, like a repo-scoped part.
struct RepoPart {
    file: PathBuf,
}

impl Part for RepoPart {
    fn name(&self) -> &'static str {
        "repo"
    }
    fn describe(&self) -> &'static str {
        "Adds a repo-level hook."
    }
    fn detect(&self) -> bool {
        true
    }
    fn plan(&self, _ctx: &InstallCtx) -> Result<Vec<Edit>> {
        Ok(vec![Edit {
            file: self.file.clone(),
            kind: EditKind::JsonInsert {
                pointer: "/hooks/PreToolUse/-".into(),
                value: json!({"matcher": "Bash", "hooks": []}),
            },
            preci_id: "repo.hook".into(),
        }])
    }
}

#[test]
fn apply_in_another_repo_does_not_undo_the_first_repos_edit() {
    let f = fixture();
    let repo_a = f.ctx.home.join("repo-a").join("settings.json");
    let repo_b = f.ctx.home.join("repo-b").join("settings.json");
    apply(
        &[&RepoPart {
            file: repo_a.clone(),
        }],
        &f.ctx,
        false,
    )
    .unwrap();
    apply(
        &[&RepoPart {
            file: repo_b.clone(),
        }],
        &f.ctx,
        false,
    )
    .unwrap();
    assert!(
        has_hook(&repo_a, "PreToolUse", "Bash"),
        "repo A keeps its hook"
    );
    assert!(has_hook(&repo_b, "PreToolUse", "Bash"));
    assert_eq!(Manifest::load(&f.ctx.config_dir).unwrap().entries.len(), 2);

    // Re-applying in repo B replaces only B's entry.
    apply(
        &[&RepoPart {
            file: repo_b.clone(),
        }],
        &f.ctx,
        false,
    )
    .unwrap();
    assert_eq!(Manifest::load(&f.ctx.config_dir).unwrap().entries.len(), 2);
    assert!(has_hook(&repo_a, "PreToolUse", "Bash"));

    // Removing the part removes it everywhere it was installed.
    remove("repo", &f.ctx).unwrap();
    assert!(!repo_a.exists() && !repo_b.exists());
}

#[test]
fn remove_of_an_unknown_part_says_nothing_is_installed() {
    let f = fixture();
    let err = remove("typo", &f.ctx).unwrap_err();
    assert!(
        matches!(&err, preci_agents::Error::NothingInstalled { part } if part == "typo"),
        "{err}"
    );
    assert!(err.to_string().contains("preci status"), "{err}");

    // Same after a real part was installed and removed.
    write(&f.settings, ORIGINAL);
    let part = FakePart {
        file: f.settings.clone(),
    };
    apply(&[&part], &f.ctx, false).unwrap();
    remove("fake", &f.ctx).unwrap();
    assert!(remove("fake", &f.ctx).is_err());
}

struct BrokenUndoPart {
    tool: String,
    marker: PathBuf,
    source: PathBuf,
}

impl Part for BrokenUndoPart {
    fn name(&self) -> &'static str {
        "broken"
    }
    fn describe(&self) -> &'static str {
        "Registers preci through a CLI that is later uninstalled."
    }
    fn detect(&self) -> bool {
        true
    }
    fn plan(&self, _ctx: &InstallCtx) -> Result<Vec<Edit>> {
        Ok(vec![Edit {
            file: self.marker.clone(),
            kind: EditKind::Command {
                argv: vec![
                    self.tool.clone(),
                    "--write-file".into(),
                    self.marker.to_string_lossy().to_string(),
                    "--from".into(),
                    self.source.to_string_lossy().to_string(),
                ],
                undo: vec![
                    "preci-test-no-such-program-anywhere".into(),
                    "remove".into(),
                ],
            },
            preci_id: "broken.add".into(),
        }])
    }
}

#[test]
fn failing_undo_command_warns_drops_the_entry_and_continues() {
    let f = fixture();
    write(&f.settings, ORIGINAL);
    let marker = f.ctx.home.join("added.txt");
    let source = f.ctx.home.join("source.txt");
    write(&source, "hello");
    let broken = BrokenUndoPart {
        tool: preci_testkit::fake_tool_path()
            .to_string_lossy()
            .to_string(),
        marker: marker.clone(),
        source,
    };
    apply(&[&broken], &f.ctx, false).unwrap();
    // A second install of another part must still be removable independently.
    let part = FakePart {
        file: f.settings.clone(),
    };
    apply(&[&part], &f.ctx, false).unwrap();

    remove("broken", &f.ctx).expect("a failing undo command is a warning, not an error");
    let manifest = Manifest::load(&f.ctx.config_dir).unwrap();
    assert!(manifest.entries.iter().all(|e| e.part != "broken"));
    remove("fake", &f.ctx).unwrap();
    assert_eq!(fs::read_to_string(&f.settings).unwrap(), ORIGINAL);
}

#[cfg(windows)]
#[test]
fn command_edit_runs_cmd_shims_found_without_an_extension() {
    let f = fixture();
    let bin = f.ctx.home.join("bin");
    fs::create_dir_all(&bin).unwrap();
    let out = bin.join("ran.txt");
    // A stub like `claude.cmd`: records its arguments.
    fs::write(
        bin.join("stubtool.cmd"),
        "@echo off\r\n> \"%~dp0ran.txt\" echo args: %1 %2\r\nexit /b 0\r\n",
    )
    .unwrap();
    struct ShimPart {
        program: String,
        marker: PathBuf,
    }
    impl Part for ShimPart {
        fn name(&self) -> &'static str {
            "shim"
        }
        fn describe(&self) -> &'static str {
            "Runs a .cmd shim."
        }
        fn detect(&self) -> bool {
            true
        }
        fn plan(&self, _ctx: &InstallCtx) -> Result<Vec<Edit>> {
            Ok(vec![Edit {
                file: self.marker.clone(),
                kind: EditKind::Command {
                    argv: vec![self.program.clone(), "mcp add".into(), "a&b".into()],
                    undo: vec![self.program.clone(), "mcp remove".into()],
                },
                preci_id: "shim.add".into(),
            }])
        }
    }
    // No extension: `.cmd` must be found through PATHEXT, then run through cmd /C.
    let part = ShimPart {
        program: bin.join("stubtool").to_string_lossy().to_string(),
        marker: out.clone(),
    };
    apply(&[&part], &f.ctx, false).unwrap();
    let text = fs::read_to_string(&out).unwrap();
    assert!(text.contains("\"mcp add\""), "{text}");
    assert!(text.contains("\"a&b\""), "{text}");
    remove("shim", &f.ctx).unwrap();
}

#[test]
fn user_edit_between_two_applies_survives_removing_both_parts() {
    let f = fixture();
    write(&f.settings, ORIGINAL);
    let (a, b) = pre_and_stop(&f.settings);
    apply(&[&a], &f.ctx, false).unwrap();
    let mut v = read_json(&f.settings);
    v["model"] = json!("opus");
    fs::write(&f.settings, serde_json::to_string_pretty(&v).unwrap()).unwrap();
    apply(&[&b], &f.ctx, false).unwrap();

    remove("pre", &f.ctx).unwrap();
    remove("stop", &f.ctx).unwrap();
    assert_eq!(read_json(&f.settings)["model"], "opus");
    assert!(!has_hook(&f.settings, "PreToolUse", "Bash"));
    assert!(!has_hook(&f.settings, "Stop", "Stop"));
}
