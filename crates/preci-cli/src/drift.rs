//! Checks in the workflows on the default branch that its `.preci.yml` doesn't know.
//!
//! The two files are compared over time: with the workflows as they were when `.preci.yml` last
//! changed on that branch. Whoever changed it saw those, so a check that it left out was left out on
//! purpose. That needs no list of what someone decided, and everybody gets the same answer.

use std::collections::BTreeMap;
use std::path::{Component, Path};

use anyhow::{Result, anyhow};
use preci_core::config::{CheckDef, Config, Where, parse_config};
use preci_core::git::Repo;
use preci_core::report::name_some;
use preci_discover::{DiscoveredCheck, discover_workflows};

use crate::cmd::init::render_check;
use crate::{main_branch, repo_file, resolve, shared};

const REPO_CONFIG: &str = ".preci.yml";
const WORKFLOWS: &str = ".github/workflows";
/// Most files that are read to find the checks of one commit, and their size.
const MAX_FILES: usize = 500;

/// What `.preci.yml` lacks.
#[derive(Debug, Default)]
pub(crate) struct Drift {
    pub new: Vec<DiscoveredCheck>,
    /// Checks whose step has another command by now. `.preci.yml` has the one from before.
    pub changed: Vec<DiscoveredCheck>,
}

impl Drift {
    pub fn names(&self) -> Vec<String> {
        let all = self.new.iter().chain(&self.changed);
        all.map(|c| c.name.clone()).collect()
    }

    fn is_empty(&self) -> bool {
        self.new.is_empty() && self.changed.is_empty()
    }

    /// The same for the same checks and commands, whatever else is merged.
    fn key(&self) -> String {
        let all = self.new.iter().chain(&self.changed);
        let all: BTreeMap<&str, String> = all.map(|c| (&*c.name, command(&c.def))).collect();
        preci_core::hash::canonical_hash(&all)
    }
}

/// One line about what the workflows on the default branch have and `known` lacks, the first time
/// that there is such a check. `known`: the checks of this run and those that are off.
pub(crate) fn note(repo: &Repo, known: &Known) -> Option<String> {
    let tip = resolve::tip(repo)?;
    if main_branch::is_compared(repo, &tip) {
        return None;
    }
    // After a failure, the next run compares them again.
    let drift = find(repo, &tip, known).ok()?;
    let drift = drift.filter(|drift| !drift.is_empty());
    let news = main_branch::compared(repo, &tip, drift.as_ref().map(Drift::key).as_deref());
    let names = drift.filter(|_| news)?.names();
    Some(format!(
        "hosted CI has checks that .preci.yml does not have, or has in an older form: {}. To open a pull request that adds them, run `preci propose --update`",
        name_some(&names)
    ))
}

/// The checks that nobody has to be told about.
#[derive(Default)]
pub(crate) struct Known {
    checks: Vec<(String, String)>,
    off: Vec<String>,
}

impl Known {
    pub fn add(&mut self, config: &Config) {
        let checks = config.checks.iter();
        self.checks
            .extend(checks.map(|(name, def)| (name.clone(), command(def))));
        self.off
            .extend(config.disabled.iter().map(|off| off.check.clone()));
    }

    pub fn add_off(&mut self, names: impl Iterator<Item = String>) {
        self.off.extend(names);
    }
}

/// The command as one text, so that the same one is the same however it is written down.
fn command(def: &CheckDef) -> String {
    let text = def.run.join(" ");
    let mut words: Vec<&str> = text
        .lines()
        .filter(|line| !matches!(line.trim(), "set -e" | "set -eo pipefail"))
        .flat_map(str::split_whitespace)
        .collect();
    // An action. Another version of it is no other check.
    if let [action] = &mut words[..]
        && def.r#where == Where::Remote
        && let Some((name, _)) = action.split_once('@')
    {
        *action = name;
    }
    words.join(" ")
}

/// What the workflows of `tip` have that neither its `.preci.yml` nor `known` has. `None` when there
/// is nothing to compare.
fn find(repo: &Repo, tip: &str, known: &Known) -> Result<Option<Drift>> {
    let Some(text) = repo.show(tip, REPO_CONFIG)? else {
        return Ok(None);
    };
    let config = parse_config(&text)?;
    let mut last = repo.command();
    let last = last.args(["log", "-1", "--format=%H", tip, "--", REPO_CONFIG]);
    let out = last.output()?;
    if !out.status.success() {
        let why = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(anyhow!(
            "git could not read the history of {REPO_CONFIG}: {why}. To see why, run `git log -1 {tip}`"
        ));
    }
    let last = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if last.is_empty() || same_workflows(repo, &last, tip)? {
        return Ok(None);
    }
    let (before, now) = (workflows_of(repo, &last)?, workflows_of(repo, tip)?);

    let mut all = Known::default();
    all.add(&config);
    all.checks.extend(known.checks.iter().cloned());
    all.off.extend(known.off.iter().cloned());
    let before: Vec<(String, String)> = before
        .into_iter()
        .map(|c| (c.name.clone(), command(&c.def)))
        .collect();
    let mut drift = Drift::default();
    for check in now.into_iter().filter(DiscoveredCheck::is_check) {
        let run = command(&check.def);
        let has = |list: &[(String, String)]| list.iter().any(|(_, r)| *r == run);
        if has(&before) || has(&all.checks) || all.off.contains(&check.name) {
            continue;
        }
        let old = before.iter().find(|(name, _)| *name == check.name);
        let here = all.checks.iter().filter(|(name, _)| *name == check.name);
        let here: Vec<&String> = here.map(|(_, run)| run).collect();
        match old {
            // Someone wrote another command there, or left the check out.
            Some((_, old)) if !here.contains(&old) => {}
            Some(_) => drift.changed.push(check),
            None if here.is_empty() => drift.new.push(check),
            None => {}
        }
    }
    Ok(Some(drift))
}

fn same_workflows(repo: &Repo, a: &str, b: &str) -> Result<bool> {
    // `None`: there is no such folder. git ends with 1 then, and says nothing.
    let id = |rev: &str| {
        let spec = format!("{rev}:{WORKFLOWS}");
        let mut ask = repo.command();
        let out = ask
            .args(["rev-parse", "--verify", "--quiet", &spec])
            .output()?;
        match out.status.code() {
            Some(0) => Ok(Some(out.stdout)),
            Some(1) => Ok(None),
            _ => Err(anyhow!(
                "git could not read {spec}. To see why, run `git rev-parse {spec}`"
            )),
        }
    };
    Ok(id(a)? == id(b)?)
}

/// The checks in the workflows of `tip`, when this branch changes none of them and `tip` has others
/// than the branch began with. `None` in every other case.
pub(crate) fn newer_workflows(repo: &Repo, base: &str, tip: &str) -> Option<Vec<DiscoveredCheck>> {
    if same_workflows(repo, base, tip).unwrap_or(true) {
        return None;
    }
    let edited = repo.changed(base).ok()?;
    if edited.files.iter().any(|path| path.starts_with(WORKFLOWS)) {
        return None;
    }
    let found = workflows_of(repo, tip).ok()?;
    (!found.is_empty()).then_some(found)
}

/// The checks in the workflows of a commit. The files go to a temporary folder.
fn workflows_of(repo: &Repo, rev: &str) -> Result<Vec<DiscoveredCheck>> {
    let place = tempfile::tempdir()?;
    let entries = repo.tree_entries(rev)?;
    let wanted: Vec<_> = entries
        .into_iter()
        .filter(|e| e.mode.starts_with("100") && is_read(&e.path))
        .take(MAX_FILES)
        .collect();
    let ids = wanted.iter().map(|e| e.id.as_str());
    let texts = shared::read_blobs(repo.command(), ids)?;
    for (entry, text) in wanted.iter().zip(texts) {
        let file = place.path().join(&entry.path);
        std::fs::create_dir_all(file.parent().unwrap_or(place.path()))?;
        std::fs::write(file, text)?;
    }
    Ok(discover_workflows(place.path())?)
}

/// Whether the search for checks reads `path`. The name comes from a commit, so it has to be a plain
/// one that stays in the folder.
fn is_read(path: &str) -> bool {
    let workflow = path
        .strip_prefix(WORKFLOWS)
        .is_some_and(|rest| rest.ends_with(".yml") || rest.ends_with(".yaml"));
    let package = Path::new(path)
        .file_name()
        .is_some_and(|name| name == "package.json");
    (workflow || package)
        && !path.contains(['\\', ':'])
        && Path::new(path)
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
}

// ---- preci propose --update ------------------------------------------------------------------

/// The `.preci.yml` of commit `tip` with what its workflows have and it lacks. The rest of the file
/// stays as it is. `None` when nothing is missing.
pub(crate) fn update(repo: &Repo, tip: &str) -> Result<Option<String>> {
    let drift = find(repo, tip, &Known::default())?;
    let Some(drift) = drift.filter(|drift| !drift.is_empty()) else {
        return Ok(None);
    };
    let text = repo.show(tip, REPO_CONFIG)?.unwrap_or_default();
    let config = parse_config(&text)?;
    let new = with_checks(&text, &config, &drift).ok_or_else(|| {
        anyhow!(
            "{} can't be added, because .preci.yml is laid out in an unusual way. Add them there by hand, with the commands in {WORKFLOWS}, then run `preci propose`.",
            name_some(&drift.names())
        )
    })?;
    Ok(Some(new))
}

fn with_checks(text: &str, config: &Config, drift: &Drift) -> Option<String> {
    let mut wanted = config.checks.clone();
    let mut kept = text.to_string();
    for check in &drift.changed {
        wanted.shift_remove(&check.name);
        kept = repo_file::without(&kept, Some("checks"), &check.name);
    }
    let mut added = String::new();
    let all: Vec<&DiscoveredCheck> = drift.changed.iter().chain(&drift.new).collect();
    let names: Vec<&String> = all.iter().map(|c| &c.name).collect();
    for check in &all {
        let mut def = check.def.clone();
        def.depends_on
            .retain(|name| config.checks.contains_key(name) || names.contains(&name));
        render_check(&mut added, &check.name, &def, check.note.as_ref());
        wanted.insert(check.name.clone(), def);
    }
    let new = repo_file::with_entries(&kept, "checks", &added);
    let read = parse_config(&new).ok()?;
    let rest = Config {
        checks: config.checks.clone(),
        required_set: config.required_set.clone(),
        ..read.clone()
    };
    (read.checks == wanted && rest == *config).then_some(new)
}

#[cfg(test)]
mod tests {
    use super::*;
    use preci_discover::Source;

    fn found(name: &str, run: &str, after: &[&str]) -> DiscoveredCheck {
        let text = format!("version: 1\nchecks:\n  x: {{ run: \"{run}\", shell: true }}\n");
        let mut def = parse_config(&text).unwrap().checks["x"].clone();
        def.depends_on = after.iter().map(|name| name.to_string()).collect();
        DiscoveredCheck {
            name: name.into(),
            def,
            source: Source::Workflow,
            origin: "ci.yml#test".into(),
            note: None,
        }
    }

    #[test]
    fn a_check_is_added_and_one_is_replaced_and_the_rest_stays() {
        let text = "# Ours\nversion: 1\nchecks:\n  # Fast\n  \"t/a\":\n    run: \"old\"\n    shell: true\n  unit: { run: [u] }\n\n# Said once\nmode: warn\n";
        let config = parse_config(text).unwrap();
        let drift = Drift {
            new: vec![found("t/b", "b", &["t/a", "gone"])],
            changed: vec![found("t/a", "new", &[])],
        };
        let new = with_checks(text, &config, &drift).unwrap();
        assert!(new.starts_with("# Ours\nversion: 1\nchecks:\n  # Fast\n  unit: { run: [u] }\n"));
        assert!(new.ends_with("\n\n# Said once\nmode: warn\n"), "{new}");
        let read = parse_config(&new).unwrap();
        assert_eq!(read.checks["t/a"].run, ["new"]);
        // Only what is in the file can be waited for.
        assert_eq!(read.checks["t/b"].depends_on, ["t/a"]);
        assert!(
            with_checks(
                "version: 1\nchecks: { unit: { run: [u] } }\n",
                &config,
                &drift
            )
            .is_none()
        );
    }

    #[test]
    fn the_same_command_is_the_same_however_it_is_written() {
        let same =
            |a: &str, b: &str| command(&found("x", a, &[]).def) == command(&found("x", b, &[]).def);
        assert!(same("npm  test", "set -e\\nnpm test"));
        assert!(!same("npm test", "npm test -- --all"));
    }

    #[test]
    fn only_plain_names_of_the_two_kinds_are_read() {
        for path in [
            ".github/workflows/ci.yml",
            "package.json",
            "web/package.json",
        ] {
            assert!(is_read(path), "{path}");
        }
        for path in [
            "src/ci.yml",
            "../package.json",
            "a/../../package.json",
            "a\\..\\package.json",
            "c:/package.json",
            "/package.json",
        ] {
            assert!(!is_read(path), "{path}");
        }
    }
}
