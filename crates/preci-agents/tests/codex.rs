//! Codex adapter: install and remove `hooks.json` and `config.toml`.

use std::fs;
use std::path::PathBuf;

use preci_agents::codex::CodexPart;
use preci_agents::{InstallCtx, apply, remove};
use serde_json::Value;

struct Env {
    _dir: tempfile::TempDir,
    ctx: InstallCtx,
    codex_home: PathBuf,
}

fn env() -> Env {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let codex_home = home.join(".codex");
    fs::create_dir_all(&codex_home).unwrap();
    Env {
        ctx: InstallCtx {
            home,
            config_dir: dir.path().join("cfg"),
            preci_exe: dir.path().join("bin").join("preci.exe"),
            repo: None,
        },
        codex_home,
        _dir: dir,
    }
}

const CONFIG: &str = "# my codex setup\nmodel = \"gpt-5\"   # keep this\n\n[mcp_servers.other]\ncommand = \"npx\"\nargs = [\"-y\", \"thing\"]\n\n[profiles.fast]\nmodel = \"mini\"\n";
const HOOKS: &str = "{\n    \"hooks\": {\n        \"PreToolUse\": [\n            {\"matcher\": \"apply_patch\", \"hooks\": [{\"type\": \"command\", \"command\": \"lint\"}]}\n        ]\n    }\n}\n";

#[test]
fn codex_roundtrip_bytes() {
    let e = env();
    let config = e.codex_home.join("config.toml");
    let hooks = e.codex_home.join("hooks.json");
    fs::write(&config, CONFIG).unwrap();
    fs::write(&hooks, HOOKS).unwrap();
    let part = CodexPart::new()
        .with_codex_home(&e.codex_home)
        .windows(false);

    apply(&[&part], &e.ctx, false).unwrap();
    let toml = fs::read_to_string(&config).unwrap();
    assert!(toml.starts_with("# my codex setup\nmodel = \"gpt-5\"   # keep this\n"));
    assert!(toml.contains("[mcp_servers.preci]"), "{toml}");
    assert!(toml.contains("args = [\"mcp\"]"), "{toml}");
    assert!(toml.contains("[mcp_servers.other]"));
    let json: Value = serde_json::from_slice(&fs::read(&hooks).unwrap()).unwrap();
    assert_eq!(json["hooks"]["PreToolUse"].as_array().unwrap().len(), 2);

    // Applying twice replaces, it does not duplicate.
    apply(&[&part], &e.ctx, false).unwrap();
    let json: Value = serde_json::from_slice(&fs::read(&hooks).unwrap()).unwrap();
    assert_eq!(json["hooks"]["PreToolUse"].as_array().unwrap().len(), 2);
    assert_eq!(
        fs::read_to_string(&config)
            .unwrap()
            .matches("[mcp_servers.preci]")
            .count(),
        1
    );

    remove("codex", &e.ctx).unwrap();
    assert_eq!(fs::read(&config).unwrap(), CONFIG.as_bytes());
    assert_eq!(fs::read(&hooks).unwrap(), HOOKS.as_bytes());
}

#[test]
fn codex_roundtrip_when_files_absent() {
    let e = env();
    let part = CodexPart::new()
        .with_codex_home(&e.codex_home)
        .windows(false);
    apply(&[&part], &e.ctx, false).unwrap();
    assert!(e.codex_home.join("config.toml").is_file());
    assert!(e.codex_home.join("hooks.json").is_file());
    let doc: ::toml_edit::DocumentMut = fs::read_to_string(e.codex_home.join("config.toml"))
        .unwrap()
        .parse()
        .expect("the created config.toml is valid TOML");
    let server = &doc["mcp_servers"]["preci"];
    assert!(server["command"].as_str().unwrap().contains("preci"));
    assert_eq!(server["args"].as_array().unwrap().len(), 1);
    assert_eq!(
        server["args"].as_array().unwrap().get(0).unwrap().as_str(),
        Some("mcp")
    );
    remove("codex", &e.ctx).unwrap();
    assert!(!e.codex_home.join("config.toml").exists());
    assert!(!e.codex_home.join("hooks.json").exists());
}

#[test]
fn codex_hooks_call_preci_with_the_codex_events() {
    let e = env();
    let part = CodexPart::new()
        .with_codex_home(&e.codex_home)
        .windows(false);
    apply(&[&part], &e.ctx, false).unwrap();
    let json: Value =
        serde_json::from_slice(&fs::read(e.codex_home.join("hooks.json")).unwrap()).unwrap();
    let pre = &json["hooks"]["PreToolUse"][0];
    assert_eq!(pre["matcher"], "Bash");
    let cmd = pre["hooks"][0]["command"].as_str().unwrap();
    assert!(cmd.contains("preci"), "{cmd}");
    assert!(cmd.ends_with("hook codex pre-tool-use"), "{cmd}");
    assert!(cmd.starts_with('"'), "the path is quoted: {cmd}");
    let stop = json["hooks"]["Stop"][0]["hooks"][0]["command"]
        .as_str()
        .unwrap();
    assert!(stop.ends_with("hook codex stop"), "{stop}");
}

#[test]
fn codex_refuses_invalid_toml_and_changes_nothing() {
    let e = env();
    let config = e.codex_home.join("config.toml");
    fs::write(&config, "model = [unterminated").unwrap();
    let part = CodexPart::new()
        .with_codex_home(&e.codex_home)
        .windows(false);
    assert!(apply(&[&part], &e.ctx, false).is_err());
    assert_eq!(
        fs::read_to_string(&config).unwrap(),
        "model = [unterminated"
    );
    assert!(!e.codex_home.join("hooks.json").exists());
}

fn env_with_exe(exe: &str) -> Env {
    let mut e = env();
    e.ctx.preci_exe = PathBuf::from(exe);
    e
}

#[test]
fn codex_windows_shape_is_the_bare_forward_slash_path() {
    let e = env_with_exe("C:\\tools\\preci\\preci.exe");
    let part = CodexPart::new()
        .with_codex_home(&e.codex_home)
        .windows(true);
    apply(&[&part], &e.ctx, false).unwrap();
    let json: Value =
        serde_json::from_slice(&fs::read(e.codex_home.join("hooks.json")).unwrap()).unwrap();
    let h = &json["hooks"]["PreToolUse"][0]["hooks"][0];
    assert_eq!(
        h["commandWindows"],
        "C:/tools/preci/preci.exe hook codex pre-tool-use"
    );
    assert!(
        h["command"]
            .as_str()
            .unwrap()
            .ends_with("hook codex pre-tool-use")
    );
    let stop = &json["hooks"]["Stop"][0]["hooks"][0];
    assert_eq!(
        stop["commandWindows"],
        "C:/tools/preci/preci.exe hook codex stop"
    );
}

#[test]
fn codex_windows_refuses_a_path_with_spaces_and_writes_nothing() {
    for exe in [
        "C:\\Program Files\\preci\\preci.exe",
        "C:\\a&b\\preci.exe",
        "C:\\100%\\preci.exe",
    ] {
        let e = env_with_exe(exe);
        let part = CodexPart::new()
            .with_codex_home(&e.codex_home)
            .windows(true);
        let err = apply(&[&part], &e.ctx, false).unwrap_err().to_string();
        assert!(err.contains("without spaces"), "{err}");
        assert!(err.ends_with("`preci add codex`."), "{err}");
        assert!(!e.codex_home.join("hooks.json").exists());
        assert!(!e.codex_home.join("config.toml").exists());
    }
}

#[test]
fn codex_unix_shape_has_no_command_windows() {
    let e = env_with_exe("/opt/my tools/preci");
    let part = CodexPart::new()
        .with_codex_home(&e.codex_home)
        .windows(false);
    apply(&[&part], &e.ctx, false).unwrap();
    let json: Value =
        serde_json::from_slice(&fs::read(e.codex_home.join("hooks.json")).unwrap()).unwrap();
    let h = &json["hooks"]["PreToolUse"][0]["hooks"][0];
    assert!(h.get("commandWindows").is_none());
    assert!(h["command"].as_str().unwrap().starts_with('"'));
}
