//! Hooks of Claude Code that could answer a question of preci's MCP server for the person.
//!
//! `Elicitation` and `ElicitationResult` hooks can. What a hook does can't be seen from outside, so
//! each one that could is named, also one that only watches.
//! <https://code.claude.com/docs/en/hooks#elicitation>

use std::path::{Path, PathBuf};

use preci_core::starter::{Process, everyone_above};
use serde_json::Value;

use super::rules::{Places, settings_files};
use super::wsl;

/// The files with such hooks that count in `dir`. `Err` says why nobody can tell.
pub(super) fn files(dir: &Path) -> Result<Vec<String>, String> {
    let places = Places::here(dir)?;
    let mut found = Vec::new();
    let mut look = |file: PathBuf| -> Result<(), String> {
        let name = file.display().to_string();
        match read(&file) {
            Ok(Some(settings)) if could_answer(&settings) => found.push(name),
            Ok(_) => {}
            Err(()) => return Err(format!("the settings in {name} can't be read")),
        }
        Ok(())
    };
    let settings = settings_files(&places);
    let settings = settings
        .ok_or("an organization has settings for Claude Code where preci can't read them")?;
    for file in settings {
        look(file)?;
    }
    for folder in &places.settings {
        for plugin in installed(&folder.join("plugins"))? {
            files_of_plugin(&plugin)
                .into_iter()
                .try_for_each(&mut look)?;
        }
    }
    for claude in everyone_above(Process::is_claude) {
        let line = claude.command_line.as_deref().unwrap_or_default();
        if line.contains("--plugin-url") {
            return Err(
                "Claude Code was started with a plugin from the network, and preci can't read that"
                    .into(),
            );
        }
        for plugin in plugin_dirs(line) {
            files_of_plugin(&plugin)
                .into_iter()
                .try_for_each(&mut look)?;
        }
    }
    for (name, settings) in wsl::policies()? {
        if could_answer(&settings) {
            found.push(name);
        }
    }
    found.sort();
    found.dedup();
    Ok(found)
}

/// `Ok(None)` when there is no such file, or an empty one.
fn read(file: &Path) -> Result<Option<Value>, ()> {
    match std::fs::read_to_string(file) {
        Ok(text) => match text.trim_start_matches('\u{feff}').trim() {
            "" => Ok(None),
            text => serde_json::from_str(text).map(Some).map_err(|_| ()),
        },
        Err(e) if super::rules::is_absent(&e) => Ok(None),
        Err(_) => Err(()),
    }
}

/// Where the plugins of `folder` (`~/.claude/plugins`) are, turned off or not.
fn installed(folder: &Path) -> Result<Vec<PathBuf>, String> {
    let list = folder.join("installed_plugins.json");
    let broken = || format!("the list of plugins in {} can't be read", list.display());
    let Some(list) = read(&list).map_err(|()| broken())? else {
        return Ok(Vec::new());
    };
    let plugins = list["plugins"].as_object().ok_or_else(broken)?;
    let installs = plugins.values().flat_map(|p| match p {
        Value::Array(all) => all.iter().collect(),
        one => vec![one],
    });
    let paths = installs.filter_map(|i| i["installPath"].as_str());
    Ok(paths.map(PathBuf::from).collect())
}

/// The files of a plugin that can hold hooks. Its manifest can name others.
fn files_of_plugin(plugin: &Path) -> Vec<PathBuf> {
    let manifest = plugin.join(".claude-plugin").join("plugin.json");
    let mut files = vec![plugin.join("hooks").join("hooks.json")];
    if let Ok(Some(said)) = read(&manifest) {
        let named = match &said["hooks"] {
            Value::Array(all) => all.iter().collect(),
            one => vec![one],
        };
        files.extend(named.iter().filter_map(|n| Some(plugin.join(n.as_str()?))));
    }
    files.push(manifest);
    files
}

/// The folders behind each `--plugin-dir` of a command line.
fn plugin_dirs(line: &str) -> Vec<PathBuf> {
    let after = line.split("--plugin-dir").skip(1);
    after
        .map(|rest| {
            let rest = rest.trim_start_matches(['=', ' ', '\0']);
            // Windows keeps the quotes. Elsewhere they are gone, and the next option ends the folder.
            let folder = match rest.strip_prefix('"') {
                Some(quoted) => quoted.split('"').next(),
                None => rest.split(" --").next(),
            };
            PathBuf::from(folder.unwrap_or_default().trim())
        })
        .collect()
}

/// Whether hooks in `settings` could answer a question of preci.
fn could_answer(settings: &Value) -> bool {
    // A plugin's manifest and settings have them below `hooks`; so does `hooks.json`.
    let in_list = |hooks: &Value| {
        ["Elicitation", "ElicitationResult"].iter().any(|event| {
            let groups = hooks[event].as_array();
            groups.is_some_and(|groups| groups.iter().any(|g| matches(g["matcher"].as_str())))
        })
    };
    match &settings["hooks"] {
        Value::Array(all) => all.iter().any(in_list),
        hooks => in_list(hooks),
    }
}

/// Whether a matcher could mean preci's server. Only a plain list of other names surely doesn't.
fn matches(matcher: Option<&str>) -> bool {
    let matcher = matcher.unwrap_or_default().trim().to_lowercase();
    let plain = |c: char| c.is_ascii_alphanumeric() || "_-|, :".contains(c);
    matcher.is_empty() || matcher.contains("preci") || !matcher.chars().all(plain)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_hook_for_other_servers_cant_answer() {
        for (matcher, could) in [
            (json!("*"), true),
            (json!(""), true),
            (json!(null), true),
            (json!("preci"), true),
            (json!("github|preci"), true),
            (json!("p.*"), true),
            (json!("^(?!github)"), true),
            (json!("github"), false),
            (json!("github|my-server"), false),
        ] {
            for event in ["Elicitation", "ElicitationResult"] {
                let group =
                    json!({"matcher": matcher, "hooks": [{"type": "command", "command": "x"}]});
                let settings = json!({"hooks": {event: [group]}});
                assert_eq!(could_answer(&settings), could, "{settings}");
            }
        }
        let other = json!({"hooks": {"PreToolUse": [{"matcher": "*", "hooks": []}]}});
        assert!(!could_answer(&other));
        assert!(!could_answer(&json!({"hooks": "./hooks.json"})));
    }

    #[test]
    fn the_folders_of_plugins_are_found_in_a_command_line() {
        let line = r#""C:\a b\claude.exe" --plugin-dir "C:\x y\one" --plugin-dir=C:\two --model x"#;
        assert_eq!(
            plugin_dirs(line),
            [PathBuf::from(r"C:\x y\one"), PathBuf::from(r"C:\two")]
        );
        assert!(plugin_dirs("claude -p hi").is_empty());
    }

    #[test]
    fn a_plugin_can_name_its_hooks_in_its_manifest() {
        let dir = tempfile::tempdir().unwrap();
        let write = |path: &str, value: Value| {
            let file = dir.path().join(path);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, value.to_string()).unwrap();
        };
        write(
            "one/.claude-plugin/plugin.json",
            json!({"name": "one", "hooks": "./more/h.json"}),
        );
        write(
            "installed_plugins.json",
            json!({"version": 2, "plugins": {"one@x": [{"installPath": dir.path().join("one")}]}}),
        );
        let plugins = installed(dir.path()).unwrap();
        assert_eq!(plugins, [dir.path().join("one")]);
        let files = files_of_plugin(&plugins[0]);
        assert!(files.contains(&dir.path().join("one").join("./more/h.json")));

        write("installed_plugins.json", json!([]));
        assert!(installed(dir.path()).is_err());
    }
}
