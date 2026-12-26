//! Tools that are here in another version than the workflow or a version file asks for.

use std::collections::{BTreeMap, BTreeSet};

use preci_core::git::Repo;
use preci_discover::skip::{self, Kept};

use super::clean_env::Env;
use crate::cmd::hosted::{versions, workflow_texts};

/// Files that name one version, and the program. rustup obeys its own file, so that one needs no word.
const FILES: [(&str, &str); 4] = [
    (".nvmrc", "node"),
    (".node-version", "node"),
    (".python-version", "python"),
    (".ruby-version", "ruby"),
];

/// One line about the tools of `copy` that are here in none of the versions asked for. `env`: the
/// variables that the checks get.
pub(super) fn others(copy: &Repo, env: &Env) -> Option<String> {
    let asked = asked(copy);
    let here = versions::of(copy, asked.keys().copied().collect(), Some(env));
    let differ: Vec<String> = asked
        .iter()
        .filter_map(|(program, asked)| {
            let here = here.get(program)?;
            let other = !asked.iter().any(|(version, _)| fits(version, here));
            let asked: Vec<String> = asked
                .iter()
                .map(|(v, from)| format!("{v} in {from}"))
                .collect();
            other.then(|| format!("{program} {here} instead of {}", asked.join(" or ")))
        })
        .collect();
    (!differ.is_empty()).then(|| {
        format!(
            "other versions here than the repo asks for: {}. A failure or a pass can come from that",
            differ.join("; ")
        )
    })
}

/// For each program the versions that are asked for, each with the file that does. Only plain numbers:
/// what `lts/*` or `>=20` stands for is not known here.
fn asked(copy: &Repo) -> BTreeMap<&'static str, BTreeSet<(String, String)>> {
    let mut all: BTreeMap<&'static str, BTreeSet<(String, String)>> = BTreeMap::new();
    let mut vague = BTreeSet::new();
    let mut add = |program: &'static str, text: &str, from: &str| {
        for word in text.split_whitespace() {
            match plain(word) {
                Some(version) => {
                    let one = (version, from.to_string());
                    all.entry(program).or_default().insert(one);
                }
                None => {
                    vague.insert(program);
                }
            }
        }
    };
    for (file, program) in FILES {
        if let Ok(text) = std::fs::read_to_string(copy.root.join(file)) {
            let lines = text.lines().filter(|l| !l.trim_start().starts_with('#'));
            add(program, &lines.collect::<Vec<_>>().join(" "), file);
        }
    }
    for (file, text) in workflow_texts(copy) {
        let Ok(read) = skip::read(&copy.root, &file, &text) else {
            continue;
        };
        for job in read.jobs.iter().filter(|j| j.kept != Some(Kept::Acts)) {
            for version in &job.versions {
                // `node-version 20`, or `.nvmrc: 20` for one from a file, which is read above.
                if let Some((_, number)) = version.asked.split_once(' ')
                    && !version.asked.contains(": ")
                {
                    add(version.program, number, &file);
                }
            }
        }
    }
    // Any version may be right then.
    all.retain(|program, _| !vague.contains(program));
    all
}

/// `20` for `v20`, `20.x` and `20.*`. `None` for anything but a number with dots.
fn plain(word: &str) -> Option<String> {
    let word = word.trim_matches(['"', '\'']);
    let word = word.strip_prefix('v').unwrap_or(word);
    let parts: Vec<&str> = word
        .split('.')
        .take_while(|part| !matches!(*part, "x" | "X" | "*"))
        .collect();
    let number = |part: &str| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit());
    (!parts.is_empty() && parts.iter().all(|part| number(part))).then(|| parts.join("."))
}

/// Whether `here` is a version that `asked` allows: `20.1` allows `20.1.4`.
fn fits(asked: &str, here: &str) -> bool {
    let mut here = here.split('.');
    asked.split('.').all(|part| here.next() == Some(part))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_version_is_compared_as_far_as_it_is_asked_for() {
        assert!(fits("20", "20.11.1") && fits("3.11", "3.11.4"));
        assert!(!fits("2", "20.11.1") && !fits("3.1", "3.11.4") && !fits("20.1.2", "20.1"));
        assert_eq!(plain("v20").as_deref(), Some("20"));
        assert_eq!(plain("18.x").as_deref(), Some("18"));
        for vague in ["lts/*", ">=20", "stable", "*", "^20.1", "pypy3.10"] {
            assert_eq!(plain(vague), None, "{vague}");
        }
    }

    #[test]
    fn versions_come_from_files_and_from_jobs_that_check() {
        let fx = preci_testkit::fixture("empty");
        fx.write(".nvmrc", "v18\n");
        fx.write(
            ".github/workflows/ci.yml",
            "on: push\njobs:\n  test:\n    runs-on: ubuntu-latest\n    steps:\n      - uses: actions/setup-node@v4\n        with: { node-version: 20.x }\n      - uses: actions/setup-python@v5\n        with: { python-version: '>=3.9' }\n      - run: npm test\n",
        );
        let asked = asked(&fx.repo);
        let node: Vec<_> = asked["node"]
            .iter()
            .map(|(v, f)| format!("{v} {f}"))
            .collect();
        assert_eq!(node, ["18 .nvmrc", "20 ci.yml"]);
        assert!(!asked.contains_key("python"), "{asked:?}");
    }
}
