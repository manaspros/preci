//! What the scripts in a `package.json` do.
//!
//! `npm run lint` is a check by its name. In many projects it is `eslint . --fix`, and that changes
//! the user's files. So the text of a script is read, but only for commands that change files or
//! publish. Any other command is fine: most scripts start a program that no list knows.

use std::path::Path;

use crate::shell;
use crate::verdict::{self, tool_name};
use crate::{NotHere, Why, read_optional};

/// The reason why a script that this step runs has to stay in hosted CI. `None` also when there is
/// no such script: then only its name counts. `dir` is the folder that the step starts in.
pub(crate) fn held_back(root: &Path, dir: Option<&str>, step: &str) -> Option<NotHere> {
    let start = enter(&[], dir.unwrap_or("."))?;
    let mut now = Some(start.clone());
    let mut outer = vec![];
    for command in shell::commands(step)? {
        // A `cd` in a subshell ends with it.
        match command.scope {
            1 => outer.push(now.clone()),
            -1 => now = outer.pop().unwrap_or(now),
            _ => {}
        }
        let words: Vec<&str> = command.words.iter().map(String::as_str).collect();
        let words = verdict::without_keywords(&words);
        if let ["cd" | "pushd", to] = words {
            now = now.and_then(|n| enter(&n, to));
            continue;
        }
        let Some(folder) = &now else { continue };
        let Some(call) = script_call(words) else {
            continue;
        };
        let Some(folder) = call
            .folder
            .map_or(Some(folder.clone()), |f| enter(folder, f))
        else {
            continue;
        };
        let file = match folder.is_empty() {
            true => "package.json".to_string(),
            false => format!("{}/package.json", folder.join("/")),
        };
        // A file that can't be read says nothing, so the name has to do.
        let Some(text) = read_optional(root, &file).ok().flatten() else {
            continue;
        };
        let Ok(scripts) = crate::scripts::package_scripts(&text, &file) else {
            continue;
        };
        if let Some(mut reason) = read(&scripts, &call, &mut vec![]) {
            // The command would run in another folder than the step.
            reason.check = reason.check.filter(|_| folder == start);
            return Some(reason);
        }
    }
    None
}

/// The folder `to`, seen from `from`. `None` if it isn't inside the repo or not known.
fn enter(from: &[String], to: &str) -> Option<Vec<String>> {
    if to.starts_with(['/', '-', '~']) || to.contains(['\\', ':', '$']) {
        return None;
    }
    let mut out = from.to_vec();
    for part in to.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                out.pop()?;
            }
            part => out.push(part.to_string()),
        }
    }
    Some(out)
}

struct Call<'a> {
    manager: &'a str,
    script: &'a str,
    folder: Option<&'a str>,
}

/// `npm test`, `pnpm --dir web run lint`, `yarn lint`, also behind `npx c8` or `timeout 60`.
fn script_call<'a>(words: &[&'a str]) -> Option<Call<'a>> {
    // They pick other packages of the workspace, whose scripts are not read.
    const PACKAGES: &[&str] = &["--filter", "-F", "--workspace", "-w", "--workspaces", "-r"];
    const FOLDER: &[&str] = &["--prefix", "-C", "--dir", "--cwd"];
    let managers = ["npm", "pnpm", "yarn", "bun"];
    let at = words
        .iter()
        .position(|w| managers.contains(&tool_name(w)))?;
    let manager = tool_name(words[at]);
    let mut folder = None;
    let mut run = false;
    let mut args = words[at + 1..].iter().copied();
    while let Some(arg) = args.next() {
        let (option, value) = match arg.split_once('=') {
            Some((option, value)) => (option, Some(value)),
            None => (arg, None),
        };
        // `yarn -w` and `pnpm -w` mean the root.
        if PACKAGES.contains(&option) && !(option == "-w" && manager != "npm") {
            return None;
        } else if FOLDER.contains(&option) {
            folder = value.or_else(|| args.next());
        } else if arg.starts_with('-') {
        } else if !run && ["run", "run-script"].contains(&arg) {
            run = true;
        } else {
            let script = match arg {
                _ if run => arg,
                // `bun test` is a test runner of its own.
                "test" | "t" if manager != "bun" => "test",
                // Without `run`, npm has no scripts of other names.
                _ if manager == "npm" => return None,
                "test" | "install" | "add" | "remove" | "exec" | "dlx" | "x" | "workspace"
                | "workspaces" | "audit" | "publish" | "pack" | "version" | "build"
                    if manager == "bun" || arg != "build" =>
                {
                    return None;
                }
                _ => arg,
            };
            return Some(Call {
                manager,
                script,
                folder,
            });
        }
    }
    None
}

/// Reads a script with its `pre` and `post` scripts, and the scripts that these run.
fn read(scripts: &[(String, String)], call: &Call, seen: &mut Vec<String>) -> Option<NotHere> {
    let name = call.script;
    if seen.iter().any(|s| s == name) || !scripts.iter().any(|(s, _)| s == name) {
        return None;
    }
    seen.push(name.to_string());
    for name in [
        format!("pre{name}"),
        name.to_string(),
        format!("post{name}"),
    ] {
        let Some((_, text)) = scripts.iter().find(|(s, _)| *s == name) else {
            continue;
        };
        for command in shell::commands(text).unwrap_or_default() {
            let words: Vec<&str> = command.words.iter().map(String::as_str).collect();
            let words = verdict::without_keywords(&words);
            let found = verdict::script_harm(words).map(|why| {
                let form =
                    (why == Why::Rewrites).then(|| verdict::checking_form(verdict::started(words)));
                NotHere {
                    why,
                    line: format!("{name}: {}", words.join(" ")),
                    check: form.flatten().map(|f| startable(call.manager, &f)),
                    is_check: true,
                }
            });
            let inner = script_call(words).filter(|c| c.folder.is_none());
            let found = found.or_else(|| read(scripts, &inner?, seen));
            if found.is_some() {
                return found;
            }
        }
    }
    None
}

/// Whether the scripts that a typed command runs are all known to end, and to change and publish
/// nothing. False when they can't be read. `dir` is the folder that the command starts in.
pub(crate) fn ends(root: &Path, dir: &str, words: &[&str]) -> bool {
    let Some(at) = words
        .iter()
        .position(|w| ["npm", "pnpm", "yarn", "bun"].contains(&tool_name(w)))
    else {
        return true;
    };
    // Scripts of other packages of the workspace, which nobody has read.
    let others = |a: &str| {
        let option = a.split('=').next().unwrap_or(a);
        ["--filter", "-F", "--workspace", "-w", "--workspaces", "-r"].contains(&option)
    };
    if words[at + 1..].iter().any(|a| others(a)) {
        return false;
    }
    let Some(call) = script_call(words) else {
        return true;
    };
    let folder = enter(&[], dir).and_then(|dir| match call.folder {
        Some(to) => enter(&dir, to),
        None => Some(dir),
    });
    let Some(folder) = folder else { return false };
    let file = [folder, vec!["package.json".to_string()]]
        .concat()
        .join("/");
    let text = read_optional(root, &file).ok().flatten();
    let scripts = text.and_then(|text| crate::scripts::package_scripts(&text, &file).ok());
    let Some(scripts) = scripts else { return false };
    if !scripts.iter().any(|(name, _)| name == call.script) {
        // `yarn eslint` is the program itself.
        return call.manager != "npm" && verdict::is_check_tool(call.script);
    }
    read(&scripts, &call, &mut vec![]).is_none() && all_end(&scripts, &call, &mut vec![])
}

/// Whether a typed command runs a script that is a server or a watcher, by its name or by what it
/// starts. False when nobody can tell.
pub(crate) fn is_server(root: &Path, dir: &str, words: &[&str]) -> bool {
    let Some(call) = script_call(words) else {
        return false;
    };
    let folder = enter(&[], dir).and_then(|dir| match call.folder {
        Some(to) => enter(&dir, to),
        None => Some(dir),
    });
    let Some(folder) = folder else { return false };
    let file = [folder, vec!["package.json".to_string()]]
        .concat()
        .join("/");
    let text = read_optional(root, &file).ok().flatten();
    let scripts = text.and_then(|text| crate::scripts::package_scripts(&text, &file).ok());
    verdict::endless(&["x", call.script])
        || scripts.is_some_and(|scripts| starts_server(&scripts, &call, &mut vec![]))
}

fn starts_server(scripts: &[(String, String)], call: &Call, seen: &mut Vec<String>) -> bool {
    if seen.iter().any(|s| s == call.script) {
        return false;
    }
    seen.push(call.script.to_string());
    let text = scripts.iter().find(|(name, _)| name == call.script);
    let commands = text.and_then(|(_, text)| shell::commands(text));
    commands.unwrap_or_default().iter().any(|command| {
        let words: Vec<&str> = command.words.iter().map(String::as_str).collect();
        verdict::endless(&words)
            || script_call(verdict::without_keywords(&words))
                .is_some_and(|c| c.folder.is_none() && starts_server(scripts, &c, seen))
    })
}

fn all_end(scripts: &[(String, String)], call: &Call, seen: &mut Vec<String>) -> bool {
    let name = call.script;
    if seen.iter().any(|s| s == name) {
        return true;
    }
    seen.push(name.to_string());
    let around = [
        format!("pre{name}"),
        name.to_string(),
        format!("post{name}"),
    ];
    let texts = scripts.iter().filter(|(s, _)| around.contains(s));
    texts.into_iter().all(|(_, text)| {
        let Some(commands) = shell::commands(text) else {
            return false;
        };
        commands.iter().all(|command| {
            let words: Vec<&str> = command.words.iter().map(String::as_str).collect();
            let inner = script_call(verdict::without_keywords(&words));
            // `npm run dev` says it by its name, too.
            let dev = |c: &Call| verdict::endless(&["x", c.script]);
            !verdict::endless(&words)
                && inner
                    .filter(|c| c.folder.is_none())
                    .is_none_or(|c| !dev(&c) && all_end(scripts, &c, seen))
        })
    })
}

/// In a script `eslint` is found in `node_modules`. Elsewhere it needs `npx` in front.
fn startable(manager: &str, command: &str) -> String {
    const PACKAGES: [&str; 11] = [
        "prettier",
        "eslint",
        "biome",
        "oxlint",
        "stylelint",
        "xo",
        "standard",
        "jest",
        "vitest",
        "playwright",
        "markdownlint-cli2",
    ];
    let first = command.split(' ').next().unwrap_or("");
    if !PACKAGES.contains(&first) {
        return command.to_string();
    }
    let start = match manager {
        "yarn" => "yarn",
        "pnpm" => "pnpm exec",
        "bun" => "bunx",
        _ => "npx",
    };
    format!("{start} {command}")
}
