//! `preci ci-only`: a check that takes too long here is left to hosted CI.

use std::path::Path;

use clap::Args;
use preci_core::config::{Config, Where, parse_config};
use preci_core::git::Repo;

use super::init::render_yml;
use super::store::fail;
use crate::repo_file::checked;

const CONFIG: &str = ".preci.yml";

#[derive(Args, Debug)]
pub struct CiOnlyArgs {
    /// The check, as `preci status` names it.
    pub check: String,
    /// Run it on this computer again.
    #[arg(long)]
    pub undo: bool,
    /// Change nothing: it stays here, and preci doesn't offer to leave it to hosted CI again.
    #[arg(long, conflicts_with = "undo")]
    pub keep: bool,
}

pub fn ci_only(args: CiOnlyArgs) -> i32 {
    match run(&args) {
        Ok(said) => {
            println!("{said}");
            0
        }
        Err(why) => fail(why),
    }
}

fn run(args: &CiOnlyArgs) -> Result<String, String> {
    let name = args.check.as_str();
    let repo = super::open_repo()
        .map_err(|e| super::with_doctor(&e))?
        .ok_or_else(|| super::NOT_A_REPO.trim_start_matches("preci: ").to_string())?;
    let file = repo.root.join(CONFIG);
    let old = match std::fs::read_to_string(&file) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => detected(&repo, name)?,
        Err(e) => {
            return Err(format!(
                "could not read {CONFIG} ({e}). Check that you can read it, then run the command again."
            ));
        }
    };
    let config = parse_config(&old).map_err(|e| format!("{e:#}"))?;
    let Some(def) = config.checks.get(name) else {
        return Err(unknown(&repo, name, &config));
    };
    if args.keep && def.r#where == Where::Remote {
        return Ok(format!(
            "`{name}` is left to hosted CI already, so nothing changed. To run it here again, run `preci ci-only {name} --undo`."
        ));
    }
    if args.keep {
        return crate::heavy::keep(&repo, name)
            .map(|()| format!("✓ `{name}` stays on this computer, and preci won't offer to leave it to hosted CI."))
            .map_err(|e| format!("could not save that ({e}). Run `preci doctor`."));
    }
    let wanted = match args.undo {
        true => Where::Local,
        false => Where::Remote,
    };
    // Undo is not for a check that a build host runs.
    if (def.r#where == Where::Remote) != args.undo {
        let now = match args.undo {
            true => "is not left to hosted CI",
            false => "is left to hosted CI already",
        };
        return Ok(format!("`{name}` {now}, so nothing changed."));
    }
    let new = with_place(&old, name, wanted).ok_or_else(|| {
        let todo = match args.undo {
            true => "Remove the line `where:` from it",
            false => "Add the line `where: remote` to it",
        };
        format!(
            "`{name}` is written in {CONFIG} in a way that preci can't edit, so nothing changed. {todo}, then run `preci doctor`."
        )
    })?;
    preci_core::atomic::write_users(&file, &new).map_err(|e| {
        format!(
            "could not write {CONFIG} ({e}). Check that you can write to this folder, then run the command again."
        )
    })?;
    // Taking it back is a no to the offer, too.
    if args.undo {
        let _ = crate::heavy::keep(&repo, name);
    }
    let mut said = match args.undo {
        true => format!("✓ `{name}` runs on this computer again."),
        false => format!("✓ `{name}` is left to hosted CI. A push no longer waits for it."),
    };
    // Only a hint: the file is written.
    if crate::resolve::has_approved(&repo).unwrap_or(false) {
        said.push_str(&format!(
            " This counts for pushes once {CONFIG} is merged to the default branch: `preci propose`."
        ));
    } else {
        said.push_str(&format!(" Commit {CONFIG} to share it."));
    }
    if !args.undo && !crate::heavy::hosted(&repo, def) {
        let workflow = match has_workflow(&repo.root) {
            true => "preci found no step in a workflow that is sure to run it on each change.",
            false => "This repo has no GitHub workflow.",
        };
        said.push_str(&format!(
            "\n{workflow} If no other CI runs `{name}`, nothing does now. To take it back, run `preci ci-only {name} --undo`."
        ));
    }
    Ok(said)
}

/// The file that `preci init` would write.
fn detected(repo: &Repo, name: &str) -> Result<String, String> {
    let found = preci_discover::discover_detected(repo).map_err(|e| e.to_string())?;
    if found.is_empty() {
        return Err(format!(
            "this repo has no {CONFIG} and preci found no checks in it, so there is no `{name}`. Run `preci init`."
        ));
    }
    Ok(render_yml(&found))
}

fn unknown(repo: &Repo, name: &str, here: &Config) -> String {
    let elsewhere = crate::resolve::resolve(repo).ok();
    if let Some(r) = elsewhere.filter(|r| r.config.checks.contains_key(name)) {
        let file = r.origins.get(name).map_or(CONFIG, String::as_str);
        return format!(
            "`{name}` comes from {}, so only that file can leave it to hosted CI. Set `where: remote` there, then run `preci propose` in that repo.",
            r.place(file)
        );
    }
    let names: Vec<&str> = here.checks.keys().map(String::as_str).collect();
    format!(
        "{CONFIG} has no check `{name}`. It has: {}. Run the command again with one of these.",
        names.join(", ")
    )
}

fn has_workflow(root: &Path) -> bool {
    let files = std::fs::read_dir(root.join(".github/workflows"));
    files.is_ok_and(|mut files| {
        files.any(|f| {
            let path = f.map(|f| f.path()).unwrap_or_default();
            path.extension()
                .is_some_and(|end| end == "yml" || end == "yaml")
        })
    })
}

/// `text` with this `where` for the check `name`, all else as it was. `None` when the file is laid
/// out in a way that this can't edit.
fn with_place(text: &str, name: &str, place: Where) -> Option<String> {
    let mut lines: Vec<String> = text.split_inclusive('\n').map(str::to_string).collect();
    let entry = Entry::find(&lines, name)?;
    let end = if text.contains("\r\n") { "\r\n" } else { "\n" };
    match entry.child {
        // `lint: { run: [a] }`
        None => {
            let line = &mut lines[entry.key];
            for there in ["where: remote, ", ", where: remote"] {
                *line = line.replacen(there, "", 1);
            }
            if place == Where::Remote {
                let at = line.find('{')? + 1;
                let gap = if line[at..].starts_with(' ') { " " } else { "" };
                line.insert_str(at, &format!("{gap}where: remote,"));
            }
        }
        Some(child) => {
            let says = |line: &String| depth(line) == child && line.trim().starts_with("where:");
            let there = (entry.key + 1..entry.end).find(|n| says(&lines[*n]));
            let new = format!("{}where: remote{end}", " ".repeat(child));
            match (there, place) {
                (Some(at), Where::Remote) => lines[at] = new,
                (Some(at), _) => drop(lines.remove(at)),
                (None, Where::Remote) => lines.insert(entry.key + 1, new),
                (None, _) => {}
            }
        }
    }
    checked(text, lines.concat(), |config| {
        if let Some(def) = config.checks.get_mut(name) {
            def.r#where = place;
        }
    })
}

fn depth(line: &str) -> usize {
    line.len() - line.trim_start_matches(' ').len()
}

/// Where a check stands in the lines of the file.
struct Entry {
    key: usize,
    /// The first line after it.
    end: usize,
    /// How far its settings are indented. `None` when they stand in braces behind the name.
    child: Option<usize>,
}

impl Entry {
    fn find(lines: &[String], name: &str) -> Option<Entry> {
        let says_something = |line: &str| !matches!(line.trim().chars().next(), None | Some('#'));
        let checks = lines.iter().position(|line| line.starts_with("checks:"))?;
        let below = |from: usize, least: usize| {
            let rest = lines.iter().enumerate().skip(from + 1);
            rest.filter(|(_, line)| says_something(line))
                .take_while(move |(_, line)| depth(line) > least)
        };
        let names = [
            format!("{name}:"),
            format!("\"{name}\":"),
            format!("'{name}':"),
        ];
        let level = below(checks, 0).next().map(|(_, line)| depth(line))?;
        let (key, value) = below(checks, 0)
            .filter(|(_, line)| depth(line) == level)
            .find_map(|(at, line)| {
                let value = names
                    .iter()
                    .find_map(|n| line.trim().strip_prefix(n.as_str()));
                Some((at, value?.trim()))
            })?;
        if value.starts_with('{') {
            let end = key + 1;
            return value.contains('}').then_some(Entry {
                key,
                end,
                child: None,
            });
        }
        let child = below(key, level).next().map(|(_, line)| depth(line))?;
        let end = below(key, level).last().map_or(key + 1, |(at, _)| at + 1);
        Some(Entry {
            key,
            end,
            child: Some(child),
        })
    }
}
