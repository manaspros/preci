//! Small repos made of a few files. The commands in them are only looked at, never run.
#![allow(dead_code)]

use preci_core::config::Where;
use preci_discover::{DiscoveredCheck, Note, discover};
use preci_testkit::fixture;

pub fn found(files: &[(&str, &str)]) -> Vec<DiscoveredCheck> {
    let fx = fixture("empty");
    for (path, text) in files {
        fx.write(path, text);
    }
    discover(&fx.repo).unwrap()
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
