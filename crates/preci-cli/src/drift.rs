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
use preci_core::policy::Effective;
use preci_core::proc::{Held, Input};
use preci_core::report::name_some;
use preci_discover::{DiscoveredCheck, discover_workflows};

use crate::cmd::init::{flow, render_check};
use crate::{main_branch, repo_file, resolve, shared};

const REPO_CONFIG: &str = ".preci.yml";
const WORKFLOWS: &str = ".github/workflows";
/// Most files that are read to find the checks of one commit, and their size.
pub(crate) const MAX_FILES: usize = 500;

/// What `.preci.yml` lacks.
#[derive(Debug, Default)]
pub(crate) struct Drift {
    pub new: Vec<DiscoveredCheck>,
    /// Checks whose step has another command by now. `.preci.yml` has the one from before.
    pub changed: Vec<Changed>,
}

#[derive(Debug)]
pub(crate) struct Changed {
    before: CheckDef,
    now: DiscoveredCheck,
}

impl Drift {
    fn all(&self) -> impl Iterator<Item = &DiscoveredCheck> {
        self.new.iter().chain(self.changed.iter().map(|c| &c.now))
    }

    pub fn names(&self) -> Vec<String> {
        self.all().map(|c| c.name.clone()).collect()
    }

    fn is_empty(&self) -> bool {
        self.new.is_empty() && self.changed.is_empty()
    }

    /// The same for the same checks and commands, whatever else is merged.
    fn key(&self) -> String {
        let all: BTreeMap<&str, String> = self.all().map(|c| (&*c.name, command(&c.def))).collect();
        preci_core::hash::canonical_hash(&all)
    }
}

/// One line about what the workflows on the default branch have and neither its `.preci.yml` nor
/// `known` has, until someone saw it: see [`main_branch::shown`].
pub(crate) fn note(repo: &Repo, known: &Known) -> Option<String> {
    let repo = &repo.offline();
    let tip = resolve::tip(repo)?;
    let news = match main_branch::news(repo, &tip) {
        Some(news) => news,
        None => {
            // After a failure, the next run compares them again.
            let drift = find(repo, &tip, known).ok()?;
            let drift = drift.filter(|drift| !drift.is_empty());
            let news = drift.map(|drift| main_branch::News {
                key: drift.key(),
                text: format!(
                    "hosted CI has checks that .preci.yml does not have, or has in an older form: {}. To open a pull request that adds them, run `preci propose --update`",
                    name_some(&drift.names())
                ),
            });
            main_branch::compared(repo, &tip, news)
        }
    };
    news.map(|news| news.text)
}

/// The checks that nobody has to be told about, besides those of `.preci.yml` on the default branch:
/// what the shared checks have. An edit that is only here is nothing that the others know.
#[derive(Default)]
pub(crate) struct Known {
    checks: Vec<(String, String)>,
    off: Vec<String>,
}

impl Known {
    pub fn of(approved: Option<&Effective>) -> Known {
        let mut known = Known::default();
        if let Some(approved) = approved {
            known.add(&approved.config);
            known.off.extend(approved.off.keys().cloned());
        }
        known
    }

    fn add(&mut self, config: &Config) {
        let checks = config.checks.iter();
        self.checks
            .extend(checks.map(|(name, def)| (name.clone(), command(def))));
        self.off
            .extend(config.disabled.iter().map(|off| off.check.clone()));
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
    let out = last.held_output(Input::Nothing)?;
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
    let before: Vec<(String, String, CheckDef)> = before
        .into_iter()
        .map(|c| (c.name, command(&c.def), c.def))
        .collect();
    let mut drift = Drift::default();
    for check in now.into_iter().filter(DiscoveredCheck::is_check) {
        let run = command(&check.def);
        let had = before.iter().any(|(_, r, _)| *r == run);
        let has = all.checks.iter().any(|(_, r)| *r == run);
        if had || has || all.off.contains(&check.name) {
            continue;
        }
        let old = before.iter().find(|(name, ..)| *name == check.name);
        let here = all.checks.iter().filter(|(name, _)| *name == check.name);
        let here: Vec<&String> = here.map(|(_, run)| run).collect();
        match old {
            // Someone wrote another command there, or left the check out.
            Some((_, old, _)) if !here.contains(&old) => {}
            // The shared checks have it, so there is nothing to change here.
            Some(_) if !config.checks.contains_key(&check.name) => {}
            Some((.., before)) => drift.changed.push(Changed {
                before: before.clone(),
                now: check,
            }),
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
            .held_output(Input::Nothing)?;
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

/// What the default branch has as workflows now, compared to where this branch began.
pub(crate) enum Newer {
    /// The same.
    No,
    /// Others, and this branch changes them as well.
    Edited,
    /// Their text by file name. None at all is an answer, too.
    These(BTreeMap<String, String>),
    /// Others, and why they can't be read.
    Unknown(String),
}

/// `base` is where the branch began, and `tip` the default branch now.
pub(crate) fn newer_workflows(repo: &Repo, base: &str, tip: &str) -> Newer {
    let quiet = &repo.offline();
    let texts = || -> Result<_> {
        // Both are kept after the first time, so this needs no git.
        let (before, now) = (workflow_texts(quiet, base)?, workflow_texts(quiet, tip)?);
        Ok((before != now).then_some((before, now)))
    };
    match texts() {
        Ok(None) => Newer::No,
        Ok(Some((before, _))) if before != workflows_here(repo) => Newer::Edited,
        Ok(Some((_, now))) => Newer::These(now),
        Err(e) => Newer::Unknown(format!("{e:#}")),
    }
}

/// The workflows in the files here, as [`workflow_texts`] gives those of a commit.
fn workflows_here(repo: &Repo) -> BTreeMap<String, String> {
    let files = std::fs::read_dir(repo.root.join(WORKFLOWS));
    let files = files.into_iter().flatten().flatten();
    files
        .filter_map(|file| {
            let name = file.file_name().into_string().ok()?;
            let text = std::fs::read(file.path()).ok().filter(|_| is_yaml(&name))?;
            Some((name, plain(&text)))
        })
        .collect()
}

fn is_yaml(name: &str) -> bool {
    name.ends_with(".yml") || name.ends_with(".yaml")
}

/// A checkout can have other line ends than the commit.
fn plain(text: &[u8]) -> String {
    String::from_utf8_lossy(text).replace("\r\n", "\n")
}

/// The workflows of a commit, by file name. They are kept, because the Stop hook of an agent wants
/// them at the end of each of its turns.
fn workflow_texts(repo: &Repo, rev: &str) -> Result<BTreeMap<String, String>> {
    if let Some(kept) = main_branch::kept_workflows(repo, rev) {
        return Ok(kept);
    }
    let spec = format!("{rev}:{WORKFLOWS}");
    let mut texts = BTreeMap::new();
    if repo.has_file(rev, WORKFLOWS)? {
        let entries = repo.tree_entries(&spec)?;
        let wanted: Vec<_> = entries
            .into_iter()
            .filter(|e| e.mode.starts_with("100") && is_yaml(&e.path) && !e.path.contains('/'))
            .collect();
        let ids: Vec<&str> = wanted.iter().map(|e| e.id.as_str()).collect();
        for (entry, text) in wanted.iter().zip(repo.objects(&ids)?) {
            let text =
                text.ok_or_else(|| anyhow!("{WORKFLOWS}/{} is not on this computer", entry.path))?;
            texts.insert(entry.path.clone(), plain(&text.content));
        }
    }
    main_branch::keep_workflows(repo, rev, &texts);
    Ok(texts)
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
pub(crate) fn is_read(path: &str) -> bool {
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

/// Only what the workflow says of a check that changed is changed: its command, and the folder, the
/// variables and the place if those are others than before. All else in its entry is the person's.
fn with_checks(text: &str, config: &Config, drift: &Drift) -> Option<String> {
    let mut wanted = config.checks.clone();
    let mut kept = text.to_string();
    for Changed { before, now } in &drift.changed {
        let name = &now.name;
        let def = wanted.get_mut(name)?;
        let old = def.clone();
        def.run.clone_from(&now.def.run);
        def.shell = now.def.shell;
        if before.cwd != now.def.cwd {
            def.cwd.clone_from(&now.def.cwd);
        }
        if before.r#where != now.def.r#where {
            def.r#where = now.def.r#where;
        }
        for key in before.env.keys().chain(now.def.env.keys()) {
            match now.def.env.get(key) {
                new if new == before.env.get(key) => {}
                Some(value) => drop(def.env.insert(key.clone(), value.clone())),
                None => drop(def.env.remove(key)),
            }
        }
        let mut set = |field: &str, value: Option<String>| -> Option<()> {
            kept = repo_file::with_field(&kept, "checks", name, field, value.as_deref())?;
            Some(())
        };
        set("run", Some(flow(&def.run)))?;
        if def.shell != old.shell {
            set("shell", def.shell.then(|| "true".into()))?;
        }
        if def.cwd != old.cwd {
            set("cwd", def.cwd.as_ref().map(flow))?;
        }
        if def.env != old.env {
            set("env", (!def.env.is_empty()).then(|| flow(&def.env)))?;
        }
        if def.r#where != old.r#where {
            let word = flow(&def.r#where);
            set("where", (def.r#where != Where::Local).then_some(word))?;
        }
    }
    let mut added = String::new();
    let names: Vec<&String> = drift.new.iter().map(|c| &c.name).collect();
    for check in &drift.new {
        let mut def = check.def.clone();
        def.depends_on
            .retain(|name| config.checks.contains_key(name) || names.contains(&name));
        render_check(&mut added, &check.name, &def, check.note.as_ref());
        wanted.insert(check.name.clone(), def);
    }
    let new = match added.is_empty() {
        true => kept,
        false => repo_file::with_entries(&kept, "checks", &added),
    };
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
        let text = "# Ours\nversion: 1\nchecks:\n  # Fast\n  \"t/a\":\n    run: \"old\" # why\n    shell: true\n    timeout: 5m\n    paths: [src]\n    env: { MINE: \"1\" }\n  unit: { run: [u] }\n\n# Said once\nmode: warn\n";
        let config = parse_config(text).unwrap();
        let mut now = found("t/a", "new", &[]);
        now.def.cwd = Some("web".into());
        now.def.env.insert("CI".into(), "true".into());
        let drift = Drift {
            new: vec![found("t/b", "b", &["t/a", "gone"])],
            changed: vec![Changed {
                before: found("t/a", "old", &[]).def,
                now,
            }],
        };
        let new = with_checks(text, &config, &drift).unwrap();
        // The comments and settings of a person stay with the check they are about.
        assert!(
            new.starts_with("# Ours\nversion: 1\nchecks:\n  # Fast\n  \"t/a\":\n    run: [\"new\"] # why\n    cwd: \"web\"\n    shell: true\n    timeout: 5m\n    paths: [src]\n    env: {\"CI\":\"true\",\"MINE\":\"1\"}\n  unit: { run: [u] }\n"),
            "{new}"
        );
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
