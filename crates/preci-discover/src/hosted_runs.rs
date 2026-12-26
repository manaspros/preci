//! Whether hosted CI runs a check, and whether a check is likely heavy on a person's computer.
//! Both are only said of what can be read in the repo.

use std::collections::BTreeMap;
use std::path::Path;

use preci_core::config::CheckDef;

use crate::{Note, Why, shows, workflows};

/// A command as it is compared: single spaces, and `npm test` for `npm run test`.
fn plain(command: &str) -> String {
    let words: Vec<&str> = command.split_whitespace().collect();
    words.join(" ").replace(" run test", " test")
}

/// The workflows that run when a change is pushed or proposed.
fn on_changes(root: &Path) -> BTreeMap<String, String> {
    let Ok(entries) = std::fs::read_dir(root.join(".github/workflows")) else {
        return BTreeMap::new();
    };
    entries
        .filter_map(Result::ok)
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            let yaml = name.ends_with(".yml") || name.ends_with(".yaml");
            let text = yaml.then(|| std::fs::read_to_string(e.path()).ok())??;
            workflows::runs_on_changes(&text).then_some((name, text))
        })
        .collect()
}

/// Whether a workflow of the repo in `root` runs the command `run` in `cwd` on each change, or has
/// a job that the check stands in for (`replaces`). `false` when in doubt.
pub fn hosted_runs(root: &Path, run: &[String], cwd: Option<&Path>, replaces: &[String]) -> bool {
    let files = on_changes(root);
    let stands_in = replaces.iter().any(|id| {
        let id = id.split_once(':').map_or(id.as_str(), |(id, _)| id);
        let job = id.split_once('/');
        job.is_some_and(|(file, job)| {
            files
                .get(file)
                .is_some_and(|text| workflows::has_job(text, job))
        })
    });
    if stands_in {
        return true;
    }
    shows::forget();
    let Ok(steps) = workflows::of_files(root, &files) else {
        return false;
    };
    let wanted = plain(&run.join(" "));
    let folder = |dir: Option<&Path>| {
        let dir = dir.map(|d| d.to_string_lossy().replace('\\', "/"));
        let dir = dir.unwrap_or_default();
        dir.trim_matches(['.', '/']).to_string()
    };
    steps.iter().any(|step| {
        // A step of a release, or one whose time nobody can tell, checks no change.
        let only_sometimes = matches!(
            &step.note,
            Some(Note::NotHere(n)) if matches!(n.why, Why::Condition | Why::ReleaseJob)
        );
        if only_sometimes || folder(step.def.cwd.as_deref()) != folder(cwd) {
            return false;
        }
        let text = step.def.run.join(" ");
        let dir = step.def.cwd.as_ref().map(|d| d.display().to_string());
        let read = shows::read(root, dir.as_deref(), &text);
        let mut all = std::iter::once(text.as_str())
            .chain(text.lines())
            .chain(read.commands.iter().map(String::as_str));
        all.any(|command| plain(command) == wanted)
    })
}

/// Why this check will likely be heavy here, if something in the repo says so.
pub fn likely_heavy(root: &Path, def: &CheckDef) -> Option<&'static str> {
    shows::forget();
    let text = def.run.join(" ");
    let dir = def.cwd.as_ref().map(|d| d.display().to_string());
    let read = shows::read(root, dir.as_deref(), &text);
    let commands: Vec<Vec<&str>> = text
        .lines()
        .chain(read.commands.iter().map(String::as_str))
        .map(|c| c.split_whitespace().collect())
        .collect();
    let any = |test: &dyn Fn(&[&str]) -> bool| commands.iter().any(|c| test(c));
    let tool = |words: &[&str], name: &str| {
        words
            .iter()
            .any(|w| w.rsplit(['/', '\\']).next() == Some(name))
    };
    if any(&|w| {
        (tool(w, "playwright") && w.contains(&"test")) || tool(w, "cypress") && w.contains(&"run")
    }) {
        return Some("runs tests in a browser");
    }
    if any(&|w| tool(w, "docker") && w.contains(&"build")) {
        return Some("builds a Docker image");
    }
    let workspace = [def.cwd.clone().unwrap_or_default(), Default::default()]
        .iter()
        .any(|dir| {
            let manifest = root.join(dir).join("Cargo.toml");
            std::fs::read_to_string(manifest).is_ok_and(|text| {
                text.lines()
                    .any(|l| l.trim_start().starts_with("[workspace"))
            })
        });
    let release =
        |w: &[&str]| tool(w, "cargo") && w.iter().any(|w| *w == "--release" || *w == "-r");
    (workspace && any(&release)).then_some("builds a Rust workspace in release mode")
}

#[cfg(test)]
mod tests {
    use preci_core::config::parse_config;

    use super::*;

    fn repo(files: &[(&str, &str)]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for (name, text) in files {
            let path = dir.path().join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        dir
    }

    fn argv(command: &str) -> Vec<String> {
        command.split(' ').map(String::from).collect()
    }

    fn workflow(on: &str, run: &str) -> String {
        format!(
            "on: {on}\njobs:\n  t:\n    runs-on: ubuntu-latest\n    steps:\n      - run: {run}\n"
        )
    }

    #[test]
    fn the_same_command_of_a_workflow_that_runs_on_changes() {
        let yes = repo(&[(
            ".github/workflows/ci.yml",
            &workflow("[push]", "cargo test --workspace"),
        )]);
        let runs = |root: &Path, command: &str| hosted_runs(root, &argv(command), None, &[]);
        assert!(runs(yes.path(), "cargo test --workspace"));
        assert!(!runs(yes.path(), "cargo test"));
        assert!(!hosted_runs(
            yes.path(),
            &argv("cargo test --workspace"),
            Some(Path::new("web")),
            &[]
        ));
        let by_hand = repo(&[(
            ".github/workflows/ci.yml",
            &workflow("[workflow_dispatch]", "cargo test"),
        )]);
        assert!(!runs(by_hand.path(), "cargo test"));
        let none = repo(&[]);
        assert!(!runs(none.path(), "cargo test"));
    }

    #[test]
    fn a_job_that_the_check_stands_in_for() {
        let dir = repo(&[(
            ".github/workflows/ci.yml",
            &workflow("[pull_request]", "make all"),
        )]);
        let replaces = |id: &str| hosted_runs(dir.path(), &argv("x"), None, &[id.to_string()]);
        assert!(replaces("ci.yml/t"));
        assert!(replaces("ci.yml/t: make all"));
        assert!(!replaces("ci.yml/other"));
        assert!(!replaces("nightly.yml/t"));
    }

    #[test]
    fn what_is_likely_heavy() {
        let dir = repo(&[
            ("Cargo.toml", "[workspace]\nmembers = [\"a\"]\n"),
            ("package.json", r#"{"scripts":{"e2e":"playwright test"}}"#),
        ]);
        let of = |run: &str| {
            let yml = format!(
                "version: 1\nchecks:\n  c:\n    run: [{}]\n",
                run.split(' ')
                    .map(|w| format!("\"{w}\""))
                    .collect::<Vec<_>>()
                    .join(", ")
            );
            likely_heavy(dir.path(), &parse_config(&yml).unwrap().checks["c"])
        };
        assert_eq!(of("npm run e2e"), Some("runs tests in a browser"));
        assert_eq!(of("docker build ."), Some("builds a Docker image"));
        assert_eq!(
            of("cargo build --release"),
            Some("builds a Rust workspace in release mode")
        );
        assert_eq!(of("cargo test"), None);
        assert_eq!(of("npm run lint"), None);
        let single = repo(&[("Cargo.toml", "[package]\nname = \"a\"\n")]);
        let def = parse_config("version: 1\nchecks:\n  c:\n    run: [cargo, build, --release]\n")
            .unwrap();
        assert_eq!(likely_heavy(single.path(), &def.checks["c"]), None);
    }
}
