//! Common scripts: `package.json` `test` / `lint` / `typecheck`, then Makefile targets, Taskfile
//! tasks, lefthook hooks and a pre-commit config. The first of these that yields a check wins.

use std::path::Path;

use preci_core::config::{CheckKind, Where};

use crate::{
    DiscoverError, DiscoveredCheck, Note, Source, argv, defines_target, is_file, make_def,
    package_manager, read_optional,
};

/// The package.json scripts we turn into checks, in the order they are reported.
const WANTED: [(&str, CheckKind); 3] = [
    ("test", CheckKind::Test),
    ("lint", CheckKind::Lint),
    ("typecheck", CheckKind::Typecheck),
];

pub(crate) fn discover(root: &Path) -> Result<Vec<DiscoveredCheck>, DiscoverError> {
    let mut out = Vec::new();

    if let Some(text) = read_optional(root, "package.json")? {
        let scripts = package_scripts(&text, "package.json")?;
        let pm = package_manager(root);
        for (name, kind) in WANTED {
            if scripts
                .iter()
                .any(|(s, cmd)| s == name && !is_placeholder(cmd))
            {
                // `npm test` has a shorthand; `npm run <name>` is the general form.
                let run = if name == "test" {
                    argv(&[pm, "test"])
                } else {
                    argv(&[pm, "run", name])
                };
                let reason = crate::package::held_back(root, None, &run.join(" "));
                let mut def = make_def(run, false, kind);
                if reason.is_some() {
                    def.r#where = Where::Remote;
                }
                out.push(DiscoveredCheck {
                    name: name.to_string(),
                    def,
                    source: Source::Scripts,
                    note: reason.map(Note::NotHere),
                    origin: format!("package.json#scripts.{name}"),
                });
            }
        }
    }
    if !out.is_empty() {
        return Ok(out);
    }

    // What a target of these runs is read like a script.
    let judged = |mut out: Vec<DiscoveredCheck>| {
        for check in &mut out {
            let command = check.def.run.join(" ");
            if let Some(reason) = crate::package::held_back(root, None, &command) {
                check.def.r#where = Where::Remote;
                check.note = Some(Note::NotHere(reason));
            }
        }
        Ok(out)
    };
    for makefile in ["Makefile", "makefile", "GNUmakefile"] {
        let Some(text) = read_optional(root, makefile)? else {
            continue;
        };
        for (target, kind) in WANTED {
            if defines_target(&text, target) {
                out.push(DiscoveredCheck {
                    name: target.to_string(),
                    def: make_def(argv(&["make", target]), false, kind),
                    source: Source::Scripts,
                    note: None,
                    origin: format!("{makefile}#{target}"),
                });
            }
        }
        break;
    }
    if !out.is_empty() {
        return judged(out);
    }

    taskfile(root, &mut out)?;
    if !out.is_empty() {
        return judged(out);
    }
    lefthook(root, &mut out)?;
    if !out.is_empty() {
        return Ok(out);
    }
    if is_file(root, ".pre-commit-config.yaml") {
        out.push(DiscoveredCheck {
            name: "pre-commit".to_string(),
            def: make_def(
                argv(&["pre-commit", "run", "--all-files"]),
                false,
                CheckKind::Lint,
            ),
            source: Source::Scripts,
            note: None,
            origin: ".pre-commit-config.yaml".to_string(),
        });
    }
    Ok(out)
}

/// The script `npm init` writes, which only prints an error. It is not a test suite.
pub(crate) fn is_placeholder(command: &str) -> bool {
    command.contains("no test specified")
}

/// Parse a YAML file under `root` into a generic value, if it exists.
fn read_yaml(
    root: &Path,
    names: &[&str],
) -> Result<Option<(String, serde_norway::Value)>, DiscoverError> {
    for name in names {
        if let Some(text) = read_optional(root, name)? {
            let value = serde_norway::from_str(&text).map_err(|e| DiscoverError::Parse {
                path: (*name).to_string(),
                reason: e.to_string(),
            })?;
            return Ok(Some(((*name).to_string(), value)));
        }
    }
    Ok(None)
}

/// Taskfile tasks named `test`, `lint`, `typecheck` or `check` run as `task <name>`.
fn taskfile(root: &Path, out: &mut Vec<DiscoveredCheck>) -> Result<(), DiscoverError> {
    let Some((file, doc)) = read_yaml(root, &["Taskfile.yml", "Taskfile.yaml", "taskfile.yml"])?
    else {
        return Ok(());
    };
    let Some(tasks) = doc.get("tasks").and_then(|t| t.as_mapping()) else {
        return Ok(());
    };
    let wanted = [
        ("test", CheckKind::Test),
        ("lint", CheckKind::Lint),
        ("typecheck", CheckKind::Typecheck),
        ("check", CheckKind::Other),
    ];
    for (name, kind) in wanted {
        if tasks.contains_key(name) {
            out.push(DiscoveredCheck {
                name: name.to_string(),
                def: make_def(argv(&["task", name]), false, kind),
                source: Source::Scripts,
                note: None,
                origin: format!("{file}#{name}"),
            });
        }
    }
    Ok(())
}

/// lefthook runs `lefthook run pre-push`, or `pre-commit` when there is no pre-push hook.
fn lefthook(root: &Path, out: &mut Vec<DiscoveredCheck>) -> Result<(), DiscoverError> {
    let Some((file, doc)) = read_yaml(
        root,
        &[
            "lefthook.yml",
            "lefthook.yaml",
            ".lefthook.yml",
            ".lefthook.yaml",
        ],
    )?
    else {
        return Ok(());
    };
    let has_commands = |hook: &str| {
        doc.get(hook)
            .and_then(|h| h.get("commands").or_else(|| h.get("scripts")))
            .and_then(|c| c.as_mapping())
            .is_some_and(|c| !c.is_empty())
    };
    for hook in ["pre-push", "pre-commit"] {
        if has_commands(hook) {
            out.push(DiscoveredCheck {
                name: hook.to_string(),
                def: make_def(argv(&["lefthook", "run", hook]), false, CheckKind::Other),
                source: Source::Scripts,
                note: None,
                origin: format!("{file}#{hook}"),
            });
            break;
        }
    }
    Ok(())
}

/// The `scripts` of a package.json as `(name, command)` pairs. A file with no `scripts` gives
/// an empty list; a file that is not JSON is an error that names the file.
pub(crate) fn package_scripts(
    text: &str,
    path: &str,
) -> Result<Vec<(String, String)>, DiscoverError> {
    let value: serde_json::Value =
        serde_json::from_str(text).map_err(|e| DiscoverError::Parse {
            path: path.to_string(),
            reason: e.to_string(),
        })?;
    Ok(value
        .get("scripts")
        .and_then(|s| s.as_object())
        .map(|scripts| {
            scripts
                .iter()
                .filter_map(|(k, v)| v.as_str().map(|cmd| (k.clone(), cmd.to_string())))
                .collect()
        })
        .unwrap_or_default())
}
