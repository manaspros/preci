//! Small repos made of a few files. The commands in them are only looked at, never run.
#![allow(dead_code)]

use preci_core::config::Where;
use preci_discover::{DiscoverError, DiscoveredCheck, Note, Source, discover};
use preci_testkit::fixture;

pub fn found(files: &[(&str, &str)]) -> Vec<DiscoveredCheck> {
    let fx = fixture("empty");
    for (path, text) in files {
        fx.write(path, text);
    }
    // With no other file, the test is about the steps.
    match files.iter().all(|(path, _)| path.starts_with(".github/")) {
        true => discover_step(&fx.repo).unwrap(),
        false => discover(&fx.repo).unwrap(),
    }
}

/// `name: command` of the checks that run here.
pub fn here(files: &[(&str, &str)]) -> Vec<String> {
    let local = |c: &DiscoveredCheck| c.def.r#where == Where::Local;
    let checks = found(files).into_iter().filter(local);
    checks
        .map(|c| {
            let dir = c.def.cwd.map(|d| format!(" in {}", d.display()));
            let run = c.def.run.join(" ");
            format!("{}: {run}{}", c.name, dir.unwrap_or_default())
        })
        .collect()
}

/// `name: reason` of the others.
pub fn held(files: &[(&str, &str)]) -> Vec<String> {
    let checks = found(files).into_iter();
    checks
        .filter_map(|c| match c.note {
            Some(Note::NotHere(n)) => Some(format!("{}: {:?}", c.name, n.why)),
            _ => None,
        })
        .collect()
}

/// A `ci.yml` with one job `j`: `top` are its lines above the steps, each step is one line.
pub fn job(top: &str, steps: &[&str]) -> String {
    let top: String = top.lines().map(|l| format!("    {l}\n")).collect();
    let steps: String = steps.iter().map(|s| format!("      - {s}\n")).collect();
    format!(
        "on: [push, pull_request]\njobs:\n  j:\n    runs-on: ubuntu-latest\n{top}    steps:\n{steps}"
    )
}

pub const CI: &str = ".github/workflows/ci.yml";

/// A `package.json` with these scripts.
pub fn package(scripts: &[(&str, &str)]) -> String {
    let scripts: serde_json::Map<_, _> = scripts
        .iter()
        .map(|(name, run)| ((*name).to_string(), serde_json::Value::from(*run)))
        .collect();
    serde_json::json!({ "scripts": scripts }).to_string()
}

/// [`discover`] for a workflow whose scripts nobody wrote down: each script, target and file that a
/// step names and that isn't there gets one that does no harm. So the test is about the step, and
/// not about a script that is missing. What is found only because of these files is left out.
pub fn discover_step(repo: &preci_core::git::Repo) -> Result<Vec<DiscoveredCheck>, DiscoverError> {
    let root = &repo.root;
    let mut texts = vec![];
    let mut folders = vec![root.join(".github")];
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(folder).into_iter().flatten().flatten() {
            match entry.path() {
                path if path.is_dir() => folders.push(path),
                path => texts.push(std::fs::read_to_string(path).unwrap_or_default()),
            }
        }
    }
    if texts.is_empty() {
        return discover(repo);
    }
    let before = discover(repo)?;
    let text = texts.join("\n");
    let apart = |c: char| c.is_whitespace() || "\"'`();&|,[]{}".contains(c);
    let words: Vec<&str> = text.split(apart).filter(|w| !w.is_empty()).collect();
    let name = |w: &&str| {
        let plain = |c: char| c.is_ascii_alphanumeric() || "-_:.".contains(c);
        w.starts_with(|c: char| c.is_ascii_alphabetic())
            && w.chars().all(plain)
            && !w.ends_with(':')
    };
    // `make ci` would take the place of the workflow.
    let names = words.iter().copied().filter(name).filter(|n| *n != "ci");
    let names: std::collections::BTreeSet<&str> = names.collect();
    let write = |path: &str, text: &str| {
        let file = root.join(path);
        if !file.exists() && std::fs::create_dir_all(file.parent().unwrap()).is_ok() {
            std::fs::write(file, text).unwrap();
        }
    };
    let text = |name: &&str| match name.contains("test") {
        true => (*name).to_string() + "\0jest",
        false => (*name).to_string() + "\0echo ok",
    };
    let scripts: Vec<String> = names.iter().map(text).collect();
    let scripts: Vec<(&str, &str)> = scripts.iter().filter_map(|s| s.split_once('\0')).collect();
    let targets = names.iter().filter(|n| !n.contains(':'));
    let targets: String = targets.map(|n| format!("{n}:\n\techo ok\n")).collect();
    let folders = words.iter().skip(1).zip(&words).filter(|(_, before)| {
        [
            "cd",
            "-C",
            "--prefix",
            "--dir",
            "--cwd",
            "working-directory:",
        ]
        .contains(before)
    });
    let folders = folders.map(|(folder, _)| folder.trim_matches(['.', '/']));
    let folders: Vec<&str> = folders
        .filter(|f| !f.contains(['.', '$', '~', ':']))
        .collect();
    for folder in [""].into_iter().chain(folders) {
        let at = |file: &str| match folder {
            "" => file.to_string(),
            _ => format!("{folder}/{file}"),
        };
        write(&at("package.json"), &package(&scripts));
        write(&at("Makefile"), &format!("all:\n\techo ok\n{targets}"));
        write(&at("justfile"), &format!("default:\n\techo ok\n{targets}"));
    }
    write("packages/a/package.json", &package(&scripts));
    write("pnpm-workspace.yaml", "packages: [packages/a]\n");
    write(".pre-commit-config.yaml", "repos: []\n");
    for file in words {
        let inside = !file.contains(".github")
            && !file.starts_with(['/', '~', '-', '@'])
            && !file.contains("..");
        let plain = |c: char| c.is_ascii_alphanumeric() || "-_./".contains(c);
        let ends = [".sh", ".py", ".js", ".mjs", ".cjs", ".ts", ".rb", ".php"];
        let named = file.starts_with("./") || ends.iter().any(|e| file.ends_with(e));
        if inside && named && file.chars().all(plain) && !file.ends_with(['/', '.']) {
            write(file, "# Nothing in here.\n");
        }
    }
    let from = |c: &DiscoveredCheck| {
        let same = |b: &DiscoveredCheck| (&b.name, &b.origin) == (&c.name, &c.origin);
        c.source == Source::Workflow || before.iter().any(same)
    };
    let mut found = discover(repo)?;
    found.retain(from);
    Ok(found)
}
