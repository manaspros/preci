//! Hooks of Claude Code that could answer a question of preci's MCP server for the person.
//!
//! `Elicitation` and `ElicitationResult` hooks can. What a hook does can't be seen from outside, so
//! each one that could is named, also one that only watches.
//! <https://code.claude.com/docs/en/hooks#elicitation>

use std::path::{Path, PathBuf};

use preci_core::starter::{Process, everyone_above};
use serde_json::Value;

use super::policies;
use super::rules::settings_in;

/// The files with such hooks that count in `dir`. `Err` says why nobody can tell.
pub(super) fn files(dir: &Path) -> Result<Vec<String>, String> {
    let (places, settings) = settings_in(dir)?;
    let mut plugins = Vec::new();
    for folder in &places.settings {
        plugins.extend(installed(&folder.join("plugins"))?);
    }
    for claude in everyone_above(Process::is_claude) {
        let words = claude.words().filter(|_| claude.is_claude());
        let words = words.unwrap_or_default();
        if words.iter().any(|w| w.starts_with("--plugin-url")) {
            return Err(
                "Claude Code was started with a plugin from the network, and preci can't read that"
                    .into(),
            );
        }
        plugins.extend(plugin_dirs(&words));
    }
    let mut all = settings;
    for file in plugins.iter().flat_map(|p| files_of_plugin(p)) {
        let broken = || format!("the settings in {} can't be read", file.display());
        if let Some(hooks) = read(&file).map_err(|()| broken())? {
            all.push((file.display().to_string(), hooks));
        }
    }
    let answering = all.into_iter().filter(|(_, s)| could_answer(s));
    let mut found: Vec<String> = answering.map(|(name, _)| name).collect();
    found.sort();
    found.dedup();
    Ok(found)
}

/// `Ok(None)` when there is no such file, or an empty one.
fn read(file: &Path) -> Result<Option<Value>, ()> {
    let text = policies::file(file).1?;
    text.map(|text| serde_json::from_str(&text).map_err(|_| ()))
        .transpose()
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
fn plugin_dirs(words: &[String]) -> Vec<PathBuf> {
    let dirs = words.iter().enumerate().filter_map(|(i, word)| {
        match word.strip_prefix("--plugin-dir")? {
            "" => words.get(i + 1).map(PathBuf::from),
            same => same.strip_prefix('=').map(PathBuf::from),
        }
    });
    dirs.collect()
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
        let words = |all: &[&str]| -> Vec<String> { all.iter().map(|w| w.to_string()).collect() };
        let line = [
            "claude",
            "--plugin-dir",
            r"C:\x y\one",
            r"--plugin-dir=C:\two",
            "--model",
        ];
        assert_eq!(
            plugin_dirs(&words(&line)),
            [PathBuf::from(r"C:\x y\one"), PathBuf::from(r"C:\two")]
        );
        assert!(plugin_dirs(&words(&["claude", "-p", "hi"])).is_empty());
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
