//! The manifests and lock files that an install in a workflow reads.
//!
//! preci doesn't repeat the installs of a job, because the default branch has proved them. That is
//! only true while the files that they read are the same.

use std::collections::BTreeSet;
use std::path::Path;

use crate::{shell, verdict};

/// Programs, and the files that they install from. `*` stands for anything, at one end, and `x/` for
/// all in a folder of that name.
const FAMILIES: &[(&str, &[&str])] = &[
    (
        "npm pnpm yarn bun npx pnpx bunx corepack node lerna rush",
        &[
            "package.json",
            "package-lock.json",
            "npm-shrinkwrap.json",
            "pnpm-lock.yaml",
            "pnpm-workspace.yaml",
            "yarn.lock",
            ".yarnrc",
            ".yarnrc.yml",
            ".npmrc",
            "bun.lock",
            "bun.lockb",
            "bunfig.toml",
            ".nvmrc",
            ".node-version",
            ".pnpmfile.cjs",
            ".pnpmfile.mjs",
            "patches/",
            ".yarn/",
        ],
    ),
    (
        "pip pip3 python python3 py uv poetry pdm pipenv pipx conda mamba pre-commit",
        &[
            "*requirements.txt",
            "requirements*",
            "constraints*",
            "pyproject.toml",
            "setup.py",
            "setup.cfg",
            "uv.lock",
            "uv.toml",
            "poetry.lock",
            "pdm.lock",
            "Pipfile",
            "Pipfile.lock",
            "environment.yml",
            "environment.yaml",
            ".python-version",
            ".pre-commit-config.yaml",
        ],
    ),
    (
        "bundle gem",
        &["Gemfile", "Gemfile.lock", "*.gemspec", ".ruby-version"],
    ),
    ("composer", &["composer.json", "composer.lock"]),
    (
        "cargo rustup cargo-binstall",
        &[
            "Cargo.toml",
            "Cargo.lock",
            "rust-toolchain",
            "rust-toolchain.toml",
            ".cargo/",
        ],
    ),
    ("go", &["go.mod", "go.sum", "go.work", "go.work.sum"]),
    (
        "dotnet nuget",
        &[
            "*.csproj",
            "*.fsproj",
            "*.vbproj",
            "*.sln",
            "*.slnx",
            "*.props",
            "*.targets",
            "packages.lock.json",
            "packages.config",
            "nuget.config",
            "NuGet.Config",
            "global.json",
            "dotnet-tools.json",
        ],
    ),
    ("mix", &["mix.exs", "mix.lock"]),
    ("flutter dart", &["pubspec.yaml", "pubspec.lock"]),
    ("brew", &["Brewfile", "Brewfile.lock.json"]),
    ("asdf mise", &[".tool-versions", "mise.toml", ".mise.toml"]),
];

/// What the installs in `text` read: names of files, and paths that a command names.
pub(super) fn of_text(text: &str) -> Vec<String> {
    let Some(commands) = shell::commands(text) else {
        // Not understood, so each program in it may be installing something.
        let words = text.split(|c: char| !(c.is_ascii_alphanumeric() || "_-".contains(c)));
        return words.flat_map(of_program).collect();
    };
    let mut out = Vec::new();
    for command in commands {
        let words: Vec<&str> = command.words.iter().map(String::as_str).collect();
        if !verdict::prepares_or_publishes(&words) {
            continue;
        }
        for word in &words {
            out.extend(of_program(verdict::tool_name(word)));
            // `apt-get install -y $(cat packages.txt)`, `cp ci.env .env`
            if word.contains('.') || word.contains('/') {
                out.push(word.trim_start_matches("./").to_string());
            }
        }
    }
    out
}

/// The requirements files that the installs of `text` name, and every one that these name, as paths
/// from the repo `root`. `dir`: where the commands run. `Err`: preci can't follow one of them.
pub(super) fn requirements(root: &Path, dir: &str, text: &str) -> Result<Vec<String>, String> {
    let cannot = |what: &str| {
        format!("it installs from requirements files that preci can't follow: `{what}`")
    };
    let text = text.replace("\\\n", " ");
    let about = |line: &str| {
        let words = || line.split(|c: char| c.is_whitespace() || "\"'`()".contains(c));
        let pip = words().any(|w| {
            let name =
                verdict::tool_name(w).trim_end_matches(|c: char| c.is_ascii_digit() || c == '.');
            ["pip", "pip-sync", "pipenv"].contains(&name)
        });
        pip && words().any(|w| w == "sync" || w.ends_with("pip-sync") || option(w).is_some())
    };
    let Some(line) = text.lines().find(|l| about(l)) else {
        return Ok(vec![]);
    };
    let commands = shell::commands(&text).ok_or_else(|| cannot(line.trim()))?;
    let moves = |c: &shell::Command| {
        let first = c.words.first().map(String::as_str);
        matches!(first, Some("cd" | "pushd" | "popd"))
    };
    let mut next = Vec::new();
    let mut moved = false;
    for command in &commands {
        moved |= moves(command);
        if !about(&command.words.join(" ")) {
            continue;
        }
        let shown = command.words.join(" ");
        // `bash -c "pip install -r x"`
        if moved || command.words.iter().any(|w| w.contains(' ') && about(w)) {
            return Err(cannot(&shown));
        }
        let sync = command
            .words
            .iter()
            .any(|w| verdict::tool_name(w) == "pip-sync")
            || command.words.windows(2).any(|w| w == ["pip", "sync"]);
        let named = named_in(&command.words, sync).ok_or_else(|| cannot(&shown))?;
        next.extend(named.into_iter().map(|file| (dir.to_string(), file)));
    }
    let mut seen = BTreeSet::new();
    while let Some((from, file)) = next.pop() {
        let path = joined(&from, &file).ok_or_else(|| cannot(&file))?;
        if !seen.insert(path.clone()) {
            continue;
        }
        let text = std::fs::read_to_string(root.join(&path)).map_err(|_| cannot(&path))?;
        let folder = path.rsplit_once('/').map_or("", |(folder, _)| folder);
        for line in text.replace("\r\n", "\n").replace("\\\n", " ").lines() {
            let line = line.split(" #").next().unwrap_or(line).trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if !line.starts_with('-') {
                // A folder, a file or an address, and not a name in a registry.
                let name = line.split(" --hash").next().unwrap_or(line);
                let name = name.split(';').next().unwrap_or(name);
                if !super::prepares::is_requirement(name) {
                    return Err(cannot(line));
                }
                continue;
            }
            if option(line).is_none() {
                const FINE: [&str; 9] = [
                    "-i",
                    "--index-url",
                    "--extra-index-url",
                    "--pre",
                    "--prefer-binary",
                    "--only-binary",
                    "--no-binary",
                    "--require-hashes",
                    "--trusted-host",
                ];
                let name = line.split([' ', '=']).next().unwrap_or(line);
                if !FINE.contains(&name) {
                    return Err(cannot(line));
                }
                continue;
            }
            let words: Vec<String> = line.split_whitespace().map(String::from).collect();
            let named = named_in(&words, false).ok_or_else(|| cannot(line))?;
            next.extend(named.into_iter().map(|file| (folder.to_string(), file)));
        }
    }
    Ok(seen.into_iter().collect())
}

/// Whether `word` is the option of pip for a file with requirements or constraints, and what is glued
/// to it.
pub(super) fn option(word: &str) -> Option<&str> {
    const LONG: [&str; 4] = [
        "--requirement",
        "--requirements",
        "--constraint",
        "--constraints",
    ];
    if let Some((name, value)) = word.split_once('=')
        && LONG.contains(&name)
    {
        return Some(value);
    }
    if LONG.contains(&word) {
        return Some("");
    }
    word.strip_prefix("-r").or_else(|| word.strip_prefix("-c"))
}

/// The files that `words` name. `None`: one has no name that preci can read. `all`: a word that is no
/// option is one, too.
fn named_in(words: &[String], all: bool) -> Option<Vec<String>> {
    let mut out = Vec::new();
    let mut words = words.iter();
    while let Some(word) = words.next() {
        let file = match option(word) {
            Some("") => words.next()?,
            Some(glued) => glued,
            None if all && word.contains('.') && !word.starts_with('-') => word,
            None => continue,
        };
        let plain = |c: char| c.is_alphanumeric() || "._-/@+".contains(c);
        let file = file.trim_matches(['"', '\'']);
        if file.is_empty() || !file.chars().all(plain) {
            return None;
        }
        out.push(file.to_string());
    }
    Some(out)
}

/// `file`, as seen from the folder `from`, as a path from the repo. `None`: it isn't in the repo.
fn joined(from: &str, file: &str) -> Option<String> {
    if file.starts_with('/') || from.starts_with('/') {
        return None;
    }
    let mut out: Vec<&str> = Vec::new();
    for part in from.split('/').chain(file.split('/')) {
        match part {
            "" | "." => {}
            ".." => drop(out.pop()?),
            part => out.push(part),
        }
    }
    Some(out.join("/"))
}

/// What an action reads that only prepares the runner.
pub(super) fn of_action(name: &str, key: &str, value: &str) -> Vec<String> {
    match key {
        "bundler-cache" if value == "true" => of_program("bundle").collect(),
        "run_install" if value == "true" => of_program("npm").collect(),
        // It takes its own version from there when the workflow gives none.
        _ if name.starts_with("golangci/") => of_program("go").collect(),
        _ if name.starts_with("pre-commit/") => of_program("pre-commit").collect(),
        _ => vec![],
    }
}

fn of_program(program: &str) -> impl Iterator<Item = String> + use<> {
    let family = FAMILIES
        .iter()
        .find(|(programs, _)| programs.split(' ').any(|p| p == program));
    family
        .into_iter()
        .flat_map(|(_, files)| files.iter().map(|f| f.to_string()))
}

/// The first of `changed` that is among `reads`.
pub(super) fn first_changed<'a>(reads: &[String], changed: &'a [String]) -> Option<&'a String> {
    changed.iter().find(|path| {
        let name = path.rsplit('/').next().unwrap_or(path);
        reads.iter().any(|read| {
            if read.ends_with('/') {
                return path.starts_with(read.as_str()) || path.contains(&format!("/{read}"));
            }
            match (read.strip_prefix('*'), read.strip_suffix('*')) {
                (Some(end), _) => name.ends_with(end),
                (_, Some(start)) => name.starts_with(start),
                _ if read.contains('/') => path.ends_with(read.as_str()),
                _ => name == read,
            }
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_install_reads_the_files_of_its_program() {
        let hit = |text: &str, changed: &str| {
            first_changed(&of_text(text), &[changed.to_string()]).is_some()
        };
        for (text, changed) in [
            ("npm ci", "web/package.json"),
            ("sudo npm install -g x", "package-lock.json"),
            ("pip install -r ci/dev.txt", "ci/dev.txt"),
            (
                "python -m pip install -r requirements-dev.txt",
                "requirements-dev.txt",
            ),
            ("dotnet restore", "src/App/App.csproj"),
            ("if x; then\n  bundle install\nfi", "Gemfile.lock"),
        ] {
            assert!(hit(text, changed), "{text} {changed}");
        }
        for (text, changed) in [
            // It runs here, too.
            ("npm test", "package.json"),
            ("cargo test", "Cargo.toml"),
            ("npm ci", "src/a.ts"),
            ("echo done", "package.json"),
        ] {
            assert!(!hit(text, changed), "{text} {changed}");
        }
    }
}
