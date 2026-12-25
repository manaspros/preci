//! Hooks of Claude Code that could answer a question of preci's MCP server for the person, or change
//! what the person reads before it.
//!
//! `Elicitation` and `ElicitationResult` hooks can. What a hook does can't be seen from outside, so
//! each one is named, also one that only watches. So is one with a matcher for another server: preci
//! doesn't know under which name it was added here.
//! <https://code.claude.com/docs/en/hooks#elicitation>
//!
//! `PreToolUse` and `PermissionRequest` hooks can change the input of a tool, and so the text in the
//! permission window. Only a `PermissionRequest` hook can do so while the person reads.

use std::path::{Path, PathBuf};

use preci_core::starter::{Process, everyone_above};
use serde::Serialize;
use serde_json::Value;

use super::policies;
use super::rules::settings_in;

/// The files with such hooks.
#[derive(Debug, Default, PartialEq, Eq, Serialize)]
pub(super) struct Hooks {
    /// Could give the second answer.
    pub answer: Vec<String>,
    /// Could change the text of the first window while it is open.
    pub change: Vec<String>,
    /// Could change it before it opens. The person then reads what preci gets.
    pub before: Vec<String>,
}

impl Hooks {
    /// The files that `old` doesn't have for something that matters while the person is asked.
    pub fn new_since(&self, old: &Hooks) -> Vec<String> {
        let answer = self.answer.iter().filter(|f| !old.answer.contains(f));
        let change = self.change.iter().filter(|f| !old.change.contains(f));
        let mut new: Vec<String> = answer.chain(change).cloned().collect();
        new.sort();
        new.dedup();
        new
    }
}

/// The files with such hooks that count in `dir`. `Err` says why nobody can tell.
pub(super) fn files(dir: &Path) -> Result<Hooks, String> {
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
    let with = |could: fn(&Value) -> bool| -> Vec<String> {
        let found = all.iter().filter(|(_, s)| could(s));
        let mut names: Vec<String> = found.map(|(name, _)| name.clone()).collect();
        names.sort();
        names.dedup();
        names
    };
    Ok(Hooks {
        answer: with(could_answer),
        change: with(|s| could_change(s, "PermissionRequest")),
        before: with(|s| could_change(s, "PreToolUse")),
    })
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
    has_hook(settings, &["Elicitation", "ElicitationResult"], |_| true)
}

/// Whether hooks for `event` in `settings` could change the input of `preci_approve`.
fn could_change(settings: &Value, event: &str) -> bool {
    has_hook(settings, &[event], |group| {
        could_mean_us(group["matcher"].as_str())
    })
}

/// Whether `settings` have a hook for one of `events` in a group that `counts`.
fn has_hook(settings: &Value, events: &[&str], counts: fn(&Value) -> bool) -> bool {
    // A plugin's manifest and settings have them below `hooks`; so does `hooks.json`.
    let in_list = |hooks: &Value| {
        events.iter().any(|event| {
            let groups = hooks[event].as_array();
            groups.is_some_and(|groups| groups.iter().any(counts))
        })
    };
    match &settings["hooks"] {
        Value::Array(all) => all.iter().any(in_list),
        hooks => in_list(hooks),
    }
}

/// Whether a matcher could mean `mcp__<server>__preci_approve`, whatever the server is called here.
/// Only a plain list of other tools surely doesn't.
fn could_mean_us(matcher: Option<&str>) -> bool {
    let matcher = matcher.unwrap_or_default().trim().to_lowercase();
    let plain = |c: char| c.is_ascii_alphanumeric() || "_-|, ".contains(c);
    let ours = |name: &str| name.contains("mcp") || "__preci_approve".contains(name);
    matcher.is_empty()
        || !matcher.chars().all(plain)
        || matcher.split(['|', ',']).any(|name| ours(name.trim()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn every_hook_for_questions_counts_whatever_its_matcher() {
        for matcher in [json!("*"), json!(null), json!("preci"), json!("github")] {
            for event in ["Elicitation", "ElicitationResult"] {
                let group = json!({"matcher": matcher, "hooks": []});
                let settings = json!({"hooks": {event: [group]}});
                assert!(could_answer(&settings), "{settings}");
            }
        }
        let other = json!({"hooks": {"PreToolUse": [{"matcher": "*", "hooks": []}]}});
        assert!(!could_answer(&other));
        assert!(!could_answer(&json!({"hooks": {"Elicitation": []}})));
        assert!(!could_answer(&json!({"hooks": "./hooks.json"})));
    }

    #[test]
    fn a_hook_for_other_tools_cant_change_the_text() {
        for (matcher, could) in [
            (json!(null), true),
            (json!("*"), true),
            (json!("mcp__.*"), true),
            (json!("Bash|mcp__checks__preci_approve"), true),
            (json!("preci_approve"), true),
            (json!("Bash.*"), true),
            (json!("Bash|PowerShell"), false),
            (json!("Edit, Write"), false),
        ] {
            for event in ["PreToolUse", "PermissionRequest"] {
                let settings = json!({"hooks": {event: [{"matcher": matcher, "hooks": []}]}});
                assert_eq!(could_change(&settings, event), could, "{settings}");
                assert!(!could_answer(&settings));
            }
        }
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
