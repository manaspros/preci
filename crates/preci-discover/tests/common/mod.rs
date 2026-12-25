//! Small repos made of a few files. The commands in them are only looked at, never run.
#![allow(dead_code)]

use preci_core::config::Where;
use preci_discover::{DiscoverError, DiscoveredCheck, Note, discover};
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

/// A `package.json` with these scripts.
pub fn package(scripts: &[(&str, &str)]) -> String {
    let scripts: serde_json::Map<_, _> = scripts
        .iter()
        .map(|(name, run)| ((*name).to_string(), serde_json::Value::from(*run)))
        .collect();
    serde_json::json!({ "scripts": scripts }).to_string()
}

/// Whether it runs here, or a person is asked about it. Not so what counts as harmful, or as
/// something for GitHub alone.
pub fn runs_or_asks(check: &DiscoveredCheck) -> bool {
    match &check.note {
        Some(Note::NotHere(n)) => n.why.may_be_a_check(),
        _ => true,
    }
}

/// Of these steps, each in a job of its own: those that run unasked, and those that nobody is asked
/// about.
pub fn unasked_and_refused<'a>(steps: &[&'a str]) -> (Vec<&'a str>, Vec<String>) {
    let mut unasked = vec![];
    let mut refused = vec![];
    for step in steps {
        let lines: String = step.lines().map(|l| format!("          {l}\n")).collect();
        let ci = job("", &["run: |"]) + &lines;
        let all = found(&[(CI, &ci)]);
        if all.iter().any(|c| c.def.r#where == Where::Local) {
            unasked.push(*step);
        }
        if !all.iter().all(runs_or_asks) {
            refused.push(format!("{step}: {:?}", all[0].note));
        }
    }
    (unasked, refused)
}

/// [`discover`]. A script that a step names and that isn't there is unknown here, too.
pub fn discover_step(repo: &preci_core::git::Repo) -> Result<Vec<DiscoveredCheck>, DiscoverError> {
    discover(repo)
}
