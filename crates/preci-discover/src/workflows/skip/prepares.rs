//! The commands that only prepare a job, and that nothing here has to repeat.
//!
//! A `run:` step is either a check of this repo, or each of its lines is on this list, arguments
//! included. Everything else keeps the job running: `ls dist/x` and `sha256sum -c` look harmless,
//! and a push can make them fail. What is here installs from a registry or a lock file, or can't
//! fail. The default branch has proved these commands, so they only matter when one of them or a
//! file that it reads changes.

use std::path::Path;

use serde_json::Value;

use super::super::hosted::unread;
use super::words_of;
use crate::files;

/// What is known about one line of a step.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Known {
    /// It puts a tool there, so people see it in the plan.
    pub shown: bool,
    /// It installs the packages of the `package.json` in the folder of the step.
    pub packages: bool,
    /// And that runs the scripts in it.
    pub scripts: bool,
    /// The paths that it needs.
    pub paths: Vec<String>,
}

/// The lines of `text` that say something, without the line ends that a `\` hides.
pub(super) fn lines(text: &str) -> Vec<String> {
    let text = text.replace("\r\n", "\n").replace("\\\n", " ");
    text.lines()
        .map(|l| l.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .collect()
}

/// Whether `text` only prepares.
pub(super) fn only(text: &str) -> bool {
    lines(text).iter().all(|line| known(line).is_some())
}

/// `None`: `line` isn't on the list.
pub(super) fn known(line: &str) -> Option<Known> {
    let mut all = Known::default();
    for command in line.split("&&") {
        let words = words_of(command.trim())?;
        let words: Vec<&str> = words.iter().map(String::as_str).collect();
        let one = command_of(&words)?;
        all.shown |= one.shown;
        all.packages |= one.packages;
        all.scripts |= one.scripts;
        all.paths.extend(one.paths);
    }
    Some(all)
}

fn command_of(words: &[&str]) -> Option<Known> {
    let tool = Known {
        shown: true,
        ..Known::default()
    };
    let project = |quiet: bool| Known {
        shown: true,
        packages: true,
        scripts: !quiet,
        ..Known::default()
    };
    let pip = |rest: &[&str]| pip(rest).then(|| tool.clone());
    match words {
        // The runner reads a line that starts like this as a command to itself.
        ["echo", rest @ ..] => {
            let command = rest
                .iter()
                .any(|w| w.contains("::") || w.starts_with("##["));
            (!command).then(Known::default)
        }
        ["mkdir", "-p", dirs @ ..] if !dirs.is_empty() && dirs.iter().all(|d| is_path(d)) => {
            Some(Known {
                // A file with the name of one of the folders would be in the way.
                paths: dirs.iter().flat_map(|d| folders(d)).collect(),
                ..Known::default()
            })
        }
        ["sudo", "apt-get" | "apt", ..] => command_of(&words[1..]),
        ["apt-get" | "apt", rest @ ..] => {
            let flags = "-y --yes -q -qq -yq -qy --no-install-recommends";
            let said = plain(rest, flags, "")?;
            match said.as_slice() {
                ["update"] => Some(tool),
                ["install", names @ ..] if named(names, is_name) => Some(tool),
                _ => None,
            }
        }
        ["brew", "update"] => Some(tool),
        ["brew", "install", rest @ ..] => {
            named(&plain(rest, "--cask -q --quiet", "")?, is_name).then_some(tool)
        }
        ["corepack", "enable", names @ ..] => names.iter().all(|n| is_name(n)).then_some(tool),
        ["npm", "ci", flags @ ..] => {
            let known = "--ignore-scripts --no-audit --no-fund --prefer-offline --legacy-peer-deps \
                         --silent --quiet";
            let none_left = plain(flags, known, "")?.is_empty();
            none_left.then(|| project(flags.contains(&"--ignore-scripts")))
        }
        ["npm", "install" | "i", rest @ ..] => {
            let global = rest.contains(&"-g") || rest.contains(&"--global");
            let names = plain(
                rest,
                "-g --global --no-audit --no-fund --silent --quiet",
                "",
            )?;
            (global && named(&names, is_package)).then_some(tool)
        }
        // The first one takes only what the lock file says when `CI` is set. The others have to be told.
        ["pnpm", "install" | "i", flags @ ..] => {
            let known = "--frozen-lockfile --ignore-scripts --prefer-offline";
            let none_left = plain(flags, known, "")?.is_empty();
            none_left.then(|| project(flags.contains(&"--ignore-scripts")))
        }
        ["yarn", "install", flags @ ..] | ["bun", "install" | "i", flags @ ..] => {
            let known = "--frozen-lockfile --immutable --ignore-scripts --prefer-offline \
                         --non-interactive";
            let locked = flags.contains(&"--frozen-lockfile") || flags.contains(&"--immutable");
            let none_left = plain(flags, known, "")?.is_empty();
            (locked && none_left).then(|| project(flags.contains(&"--ignore-scripts")))
        }
        ["pip" | "pip3", "install", rest @ ..]
        | ["python" | "python3", "-m", "pip", "install", rest @ ..]
        | ["uv", "pip", "install", rest @ ..] => pip(rest),
        ["pipx", "install", names @ ..] | ["uv", "tool", "install", names @ ..] => {
            named(names, is_requirement).then_some(tool)
        }
        ["cargo", "install" | "binstall", rest @ ..] => {
            let flags = "--locked --force -f -q --quiet -y --no-confirm";
            named(&plain(rest, flags, "--version --vers")?, is_name).then_some(tool)
        }
        ["cargo", "fetch"] | ["cargo", "fetch", "--locked"] | ["go", "mod", "download"] => {
            Some(tool)
        }
        ["go", "install", names @ ..] => {
            // `example.com/tool@v1`. Without a version it is a package of this repo.
            let there = |name: &str| {
                name.split_once('@').is_some_and(|(path, version)| {
                    let host = path.split('/').next().unwrap_or_default();
                    host.contains('.')
                        && !host.starts_with('.')
                        && path.chars().all(|c| is_part(c) || c == '/')
                        && !version.is_empty()
                        && version.chars().all(is_part)
                })
            };
            named(names, there).then_some(tool)
        }
        ["rustup", rest @ ..] => {
            let said = plain(rest, "--no-self-update", "--profile --toolchain")?;
            match said.as_slice() {
                ["show" | "update"] => Some(tool),
                ["default", one] if is_name(one) => Some(tool),
                ["update", names @ ..]
                | ["toolchain", "install", names @ ..]
                | ["component" | "target", "add", names @ ..]
                    if named(names, is_name) =>
                {
                    Some(tool)
                }
                _ => None,
            }
        }
        _ => None,
    }
}

/// `words` without the options in `flags`, and without those in `with_value` and the word behind them.
/// `None`: there is another option.
fn plain<'a>(words: &[&'a str], flags: &str, with_value: &str) -> Option<Vec<&'a str>> {
    let has = |list: &str, word: &str| list.split_whitespace().any(|w| w == word);
    let mut out = Vec::new();
    let mut words = words.iter();
    while let Some(word) = words.next() {
        if has(flags, word) {
            continue;
        }
        let (name, glued) = match word.split_once('=') {
            Some((name, value)) if word.starts_with('-') => (name, Some(value)),
            _ => (*word, None),
        };
        if has(with_value, name) {
            let value = match glued {
                Some(value) => value,
                None => words.next()?,
            };
            if !is_name(value) {
                return None;
            }
        } else if word.starts_with('-') {
            return None;
        } else {
            out.push(*word);
        }
    }
    Some(out)
}

/// At least one, and all of them are `good`.
fn named(names: &[&str], good: impl Fn(&str) -> bool) -> bool {
    !names.is_empty() && names.iter().all(|n| good(n))
}

fn is_part(c: char) -> bool {
    c.is_ascii_alphanumeric() || "._-+~".contains(c)
}

/// The name of a file, which an installer takes from here and not from a registry.
fn is_file(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    let ends = [
        ".tgz", ".gz", ".bz2", ".xz", ".tar", ".zip", ".whl", ".deb", ".rb", ".crate", ".egg",
    ];
    ends.iter().any(|end| name.ends_with(end))
}

/// `clang-18`, `g++`, `cargo-nextest@0.9`. No path, no option.
fn is_name(name: &str) -> bool {
    name.starts_with(|c: char| c.is_ascii_alphanumeric())
        && name.chars().all(|c| is_part(c) || "@:=".contains(c))
        && !is_file(name)
}

/// `typescript@3`, `@scope/tool@1`.
fn is_package(name: &str) -> bool {
    match name.strip_prefix('@') {
        Some(rest) => rest.split_once('/').is_some_and(|(scope, name)| {
            is_name(scope) && !scope.contains(':') && is_package(name)
        }),
        // `file:x`, `npm:x`
        None => is_name(name) && !name.contains([':', '=']),
    }
}

/// `out/logs`, somewhere in the repo or in the home folder.
fn is_path(path: &str) -> bool {
    path.starts_with(|c: char| is_part(c) || c == '/')
        && path.chars().all(|c| is_part(c) || c == '/')
}

/// `a/b/c`: `a`, `a/b`, `a/b/c`
fn folders(path: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for part in path.split('/').filter(|p| !p.is_empty() && *p != ".") {
        out.push(match out.last() {
            Some(before) => format!("{before}/{part}"),
            None => part.to_string(),
        });
    }
    out
}

fn pip(rest: &[&str]) -> bool {
    const FLAGS: &str = "-U --upgrade -q --quiet --no-cache-dir --user --system \
                         --disable-pip-version-check --pre --require-hashes --break-system-packages";
    let mut any = false;
    let mut rest = rest.iter();
    while let Some(word) = rest.next() {
        if FLAGS.split_whitespace().any(|f| f == *word) {
            continue;
        }
        any = true;
        let good = match super::reads::option(word) {
            // Which files these are, and what they name, is asked in `reads.rs`.
            Some("") => rest.next().is_some(),
            Some(_) => true,
            None => is_requirement(word),
        };
        if !good {
            return false;
        }
    }
    any
}

/// `flask`, `black[d]>=24,<25`: a name and versions, so it comes from the registry.
pub(super) fn is_requirement(text: &str) -> bool {
    let text: String = text.split_whitespace().collect();
    let end = text.find(['=', '<', '>', '!', '~']).unwrap_or(text.len());
    let (name, versions) = text.split_at(end);
    let (name, extras) = match name.split_once('[') {
        Some((name, extras)) => (name, extras.strip_suffix(']')),
        None => (name, Some("")),
    };
    let word = |c: char| c.is_ascii_alphanumeric() || "._-".contains(c);
    name.starts_with(|c: char| c.is_ascii_alphanumeric())
        && name.chars().all(word)
        && !is_file(&text)
        && extras.is_some_and(|e| e.chars().all(|c| word(c) || c == ','))
        && versions.chars().all(|c| word(c) || "=<>!~,*+".contains(c))
}

/// A range of versions, a tag, or `npm:<name>@<range>`. Anything else can be a folder of this repo.
fn from_registry(value: &str) -> bool {
    let range = |text: &str| {
        let text = text.replace("||", " ");
        text.split_whitespace().all(|word| {
            let version = word.trim_start_matches(['^', '~', '<', '>', '=']);
            version.is_empty()
                || matches!(version, "-" | "*")
                || (version.starts_with(|c: char| c.is_ascii_alphanumeric())
                    && version.chars().all(|c| is_part(c) || c == '*')
                    && !is_file(version))
        })
    };
    match value.strip_prefix("npm:") {
        Some(rest) => rest.rsplit_once('@').is_some_and(|(name, versions)| {
            is_package(name) && !versions.is_empty() && range(versions)
        }),
        None => range(value),
    }
}

/// What `said` (the content of a `package.json`, or the settings of pnpm or yarn) takes from
/// somewhere else than a registry.
fn from_elsewhere(said: &Value) -> Option<String> {
    fn texts<'a>(value: &'a Value, out: &mut Vec<&'a str>) {
        match value {
            Value::String(text) => out.push(text),
            Value::Object(map) => map.values().for_each(|v| texts(v, out)),
            Value::Array(list) => list.iter().for_each(|v| texts(v, out)),
            _ => {}
        }
    }
    const PACKAGES: [&str; 7] = [
        "dependencies",
        "devDependencies",
        "optionalDependencies",
        "peerDependencies",
        "overrides",
        "resolutions",
        "packageExtensions",
    ];
    [said, &said["pnpm"]].into_iter().find_map(|said| {
        let mut all = Vec::new();
        PACKAGES.iter().for_each(|key| texts(&said[*key], &mut all));
        let mut patches = Vec::new();
        texts(&said["patchedDependencies"], &mut patches);
        // `reads.rs` looks at each folder with that name.
        let known = |path: &&str| path.split('/').rev().skip(1).any(|part| part == "patches");
        let package = all.into_iter().find(|value| !from_registry(value));
        let found = package.or_else(|| patches.into_iter().find(|path| !known(path)));
        found.map(str::to_string)
    })
}

/// The text of a file that an install reads. `None` when there is none, and `Err` when nobody can
/// tell what it says.
fn text_of(root: &Path, path: &str) -> Result<Option<String>, String> {
    let bytes = files::bytes(root, path, None).map_err(|_| cannot_read(path))?;
    let text = bytes.map(String::from_utf8).transpose();
    text.map_err(|_| cannot_read(path))
}

fn cannot_read(path: &str) -> String {
    format!("preci can't read `{path}`, which the install reads")
}

/// Why an install of Node.js packages in `dir` can use code of this repo: a package or a patch that
/// isn't from a registry or, with `scripts`, a script that it starts by itself. There or in another
/// package of the repo. What can't be read may be all of that.
pub(super) fn own_code(root: &Path, dir: &str, scripts: bool) -> Option<String> {
    let elsewhere = |path: &str, said: &Value| {
        let what = from_elsewhere(said)?;
        Some(format!(
            "`{path}` names `{what}`, and preci can't tell that it is from a registry"
        ))
    };
    let found = |path: &str| {
        let text = match text_of(root, path) {
            Ok(text) => text?,
            Err(why) => return Some(why),
        };
        let folder = path.strip_suffix("package.json").unwrap_or_default();
        if scripts && root.join(folder).join("binding.gyp").exists() {
            return Some(format!("the install compiles `{folder}binding.gyp`"));
        }
        let Ok(package) = serde_json::from_str::<Value>(&text) else {
            return Some(cannot_read(path));
        };
        if let Some(why) = elsewhere(path, &package) {
            return Some(why);
        }
        if !scripts {
            return None;
        }
        const BY_ITSELF: [&str; 9] = [
            "preinstall",
            "install",
            "postinstall",
            "prepublish",
            "preprepare",
            "prepare",
            "postprepare",
            "dependencies",
            "pnpm:devPreinstall",
        ];
        // These only set the hooks of git, and never fail.
        const HARMLESS: [&str; 3] = ["husky", "husky install", "husky || true"];
        BY_ITSELF.iter().find_map(|name| {
            let script = package["scripts"][name].as_str()?;
            let script = script.trim();
            (!script.is_empty() && !HARMLESS.contains(&script))
                .then(|| format!("the install runs the script `{name}` of `{path}`"))
        })
    };
    let dir = dir.trim_start_matches("./").trim_matches('/');
    let dir = match dir {
        "" | "." => String::new(),
        dir => format!("{dir}/"),
    };
    let settings = |path: String| {
        let text = match text_of(root, &path) {
            Ok(text) => text?,
            Err(why) => return Some(why),
        };
        match serde_norway::from_str::<Value>(&text) {
            Ok(said) => elsewhere(&path, &said),
            Err(_) => Some(cannot_read(&path)),
        }
    };
    let first = format!("{dir}package.json");
    found(&first)
        .or_else(|| {
            // An install inside a workspace is one of the whole workspace.
            let mut folders = vec![String::new(), dir];
            folders.dedup();
            folders.into_iter().find_map(|dir| {
                settings(format!("{dir}pnpm-workspace.yaml"))
                    .or_else(|| settings(format!("{dir}.yarnrc.yml")))
            })
        })
        .or_else(|| {
            // Most repos have one package only, and then there is nothing to look for.
            let more = has_more(root, &first);
            let found = more.then(|| packages(root).iter().find_map(|path| found(path)));
            // A folder that can't be opened may have a package in it.
            found?.or_else(|| Some(unread(root)?.line))
        })
}

/// Whether the package at `path`, or the one at the top, is a workspace with others of this repo.
fn has_more(root: &Path, path: &str) -> bool {
    let workspace = |path: &str| {
        let Ok(text) = text_of(root, path) else {
            return true;
        };
        let text = text.unwrap_or_default();
        serde_json::from_str::<Value>(&text)
            .map_or(!text.is_empty(), |p| !p["workspaces"].is_null())
    };
    let of_pnpm = path.replace("package.json", "pnpm-workspace.yaml");
    workspace(path)
        || workspace("package.json")
        || root.join(of_pnpm).exists()
        || root.join("pnpm-workspace.yaml").exists()
}

/// Each `package.json` of the repo.
fn packages(root: &Path) -> Vec<String> {
    let mut out = Vec::new();
    let mut next = vec![String::new()];
    while let Some(dir) = next.pop() {
        let folder = dir.trim_end_matches('/');
        for entry in files::entries(root, folder).0 {
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            let path = format!("{dir}{name}");
            // Not through a link: it could lead back.
            let is_dir = entry.file_type().map(|t| t.is_dir());
            let is_dir = is_dir.unwrap_or_else(|e| {
                files::note(folder, e);
                false
            });
            if is_dir && !["node_modules", ".git", "target"].contains(&name.as_str()) {
                next.push(format!("{path}/"));
            } else if name == "package.json" {
                out.push(path);
            }
        }
    }
    out.sort();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_of_files_are_no_names_of_a_registry() {
        for good in ["flask", "black[d,x]>=24,<25", "a.b-c==1.*", "x ~= 2.0"] {
            assert!(is_requirement(good), "{good}");
        }
        for bad in [
            "",
            ".",
            "./x",
            "x/y",
            "x.whl",
            "x-1.0.tar.gz",
            "-e",
            "x@file:y",
            "x[",
            "$X",
        ] {
            assert!(!is_requirement(bad), "{bad}");
        }
        for good in ["typescript@3", "@a/b", "@a/b@1.2.3", "x"] {
            assert!(is_package(good), "{good}");
        }
        for bad in ["a/b", "@a", "@a/b/c", "./x", "x.tgz", "file:x", "git+ssh:x"] {
            assert!(!is_package(bad), "{bad}");
        }
    }

    #[test]
    fn an_unknown_option_is_not_on_the_list() {
        for line in [
            "cargo install x --git https://example.com/x",
            "cargo install --root=/tmp x",
            "rustup default",
            "rustup toolchain install --profile",
            "npm install typescript",
            "pip install",
            "pip install -t lib x",
            "mkdir -p",
            "echo a | sh",
            "sudo npm ci",
        ] {
            assert_eq!(known(line), None, "{line}");
        }
    }
}
