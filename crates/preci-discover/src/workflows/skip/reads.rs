//! The manifests and lock files that an install in a workflow reads.
//!
//! preci doesn't repeat the installs of a job, because the default branch has proved them. That is
//! only true while the files that they read are the same.

use crate::{shell, verdict};

/// Programs, and the files that they install from. `*` stands for anything, at one end.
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

/// What an action reads that only prepares the runner.
pub(super) fn of_action(name: &str, key: &str, value: &str) -> Vec<String> {
    match key {
        "bundler-cache" if value == "true" => of_program("bundle").collect(),
        "run_install" if value != "false" => of_program("npm").collect(),
        _ if key.ends_with("-file") => vec![value.trim_start_matches("./").to_string()],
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
        reads.iter().any(
            |read| match (read.strip_prefix('*'), read.strip_suffix('*')) {
                (Some(end), _) => name.ends_with(end),
                (_, Some(start)) => name.starts_with(start),
                _ if read.contains('/') => path.ends_with(read.as_str()),
                _ => name == read,
            },
        )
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
