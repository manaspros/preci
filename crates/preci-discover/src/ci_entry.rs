//! The repo's own CI entry point: `bin/ci`, `make ci`, `npm run ci`, `just ci`, `mise run ci`.
//!
//! The first one that exists wins and becomes a single check named `ci`, if all that it runs can run
//! here. Otherwise it is only offered, and the other places are looked at.

use std::path::Path;

use preci_core::config::{CheckKind, Where};

use crate::{
    DiscoverError, DiscoveredCheck, NotHere, Note, Source, Why, argv, defines_target, infer_kind,
    is_file, make_def, package, package_manager, read_optional, slugify, verdict,
};

pub(crate) fn discover(root: &Path) -> Result<Vec<DiscoveredCheck>, DiscoverError> {
    let Some(entry) = find(root)? else {
        return Ok(vec![]);
    };
    let steps = match entry.origin.as_str() {
        "bin/ci" => rails_steps(root)?,
        _ => vec![],
    };
    if steps.is_empty() {
        return Ok(vec![judged(root, entry)]);
    }
    let steps: Vec<_> = steps.into_iter().map(|s| judged(root, s)).collect();
    match steps.iter().all(|s| s.def.r#where == Where::Local) {
        true => Ok(vec![entry]),
        false => Ok(steps),
    }
}

/// The check as it is, or only offered when something in it can't run here.
fn judged(root: &Path, mut check: DiscoveredCheck) -> DiscoveredCheck {
    if check.note.is_some() {
        return check;
    }
    let command = check.def.run.join(" ");
    let read = package::read(root, None, &command);
    let held = read.held.clone().or_else(|| {
        // The name of the entry point says enough. A step has to be known.
        let judged = (check.name != "ci").then(|| verdict::judge(&command, None, false));
        judged.and_then(Result::err)
    });
    if let Some(reason) = held {
        check.def.r#where = Where::Remote;
        // Hosted CI may not run it either, so nobody has to wait for it.
        check.note = Some(Note::NotHere(NotHere {
            is_check: false,
            script: read.script.clone(),
            ..reason
        }));
    }
    check
}

/// The steps in `config/ci.rb`, which the `bin/ci` of Rails runs: `step "Tests", "bin/rails test"`.
fn rails_steps(root: &Path) -> Result<Vec<DiscoveredCheck>, DiscoverError> {
    const FILE: &str = "config/ci.rb";
    let runner = read_optional(root, "bin/ci")?.unwrap_or_default();
    if !runner.contains("ci.rb") && !runner.contains("ContinuousIntegration") {
        return Ok(vec![]);
    }
    let Some(text) = read_optional(root, FILE)? else {
        return Ok(vec![]);
    };
    let mut constants: Vec<(String, String)> = vec![];
    // How many `if`s the line stands in.
    let mut depth = 0;
    let mut steps = vec![];
    for line in text.lines().map(str::trim) {
        let word = line.split_whitespace().next().unwrap_or("");
        match word {
            "if" | "unless" | "case" => depth += 1,
            "end" if depth > 0 => depth -= 1,
            _ => {}
        }
        // `RAILS = "RAILS_ENV=test"`
        if let Some((name, value)) = line.split_once(" = ")
            && name.starts_with(|c: char| c.is_ascii_uppercase())
            && let [value] = &quoted(value)[..]
        {
            constants.push((format!("#{{{name}}}"), value.clone()));
        }
        let rest = line
            .strip_prefix("step")
            .filter(|r| r.starts_with([' ', '(']));
        let Some(rest) = rest else { continue };
        let texts = quoted(rest);
        // Something else than texts, such as a list of words that Ruby works out.
        let only_texts = left_over(rest).chars().all(|c| " ,()".contains(c));
        let [title, command @ ..] = &texts[..] else {
            steps.push(not_read(line));
            continue;
        };
        if !only_texts {
            steps.push(not_read(line));
            continue;
        }
        let mut command = command.join(" ");
        for (name, value) in &constants {
            command = command.replace(name, value);
        }
        if command.is_empty() {
            continue;
        }
        let kind = infer_kind(&format!("{title} {command}"));
        let mut check = DiscoveredCheck {
            name: slugify(title),
            def: make_def(vec![command.clone()], true, kind),
            source: Source::CiEntry,
            note: None,
            origin: FILE.to_string(),
        };
        // What Ruby works out isn't known here, and to a shell the rest of the line is a comment.
        let why = match () {
            _ if command.contains("#{") => Some(Why::Unclear),
            _ if depth > 0 => Some(Why::Condition),
            _ => None,
        };
        if let Some(why) = why {
            check.def.r#where = Where::Remote;
            check.note = Some(Note::NotHere(NotHere::new(why, command)));
        }
        steps.push(check);
    }
    Ok(steps)
}

/// The texts of a line of Ruby, in quotes of either kind.
fn quoted(line: &str) -> Vec<String> {
    parts(line).0
}

/// What stands between them.
fn left_over(line: &str) -> String {
    parts(line).1
}

fn parts(line: &str) -> (Vec<String>, String) {
    let (mut texts, mut rest) = (vec![], String::new());
    let mut now: Option<(char, String)> = None;
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        match &mut now {
            Some((quote, text)) if *quote == c => {
                texts.push(std::mem::take(text));
                now = None;
            }
            Some((quote, text)) => {
                // `\"` is a quote in the text.
                match (c, chars.clone().next()) {
                    ('\\', Some(next)) if next == *quote => text.extend(chars.next()),
                    _ => text.push(c),
                }
            }
            None if c == '"' || c == '\'' => now = Some((c, String::new())),
            None => rest.push(c),
        }
    }
    if let Some((quote, _)) = now {
        rest.push(quote);
    }
    (texts, rest)
}

/// A step that preci can't read.
fn not_read(line: &str) -> DiscoveredCheck {
    let mut def = make_def(vec![line.to_string()], true, CheckKind::Other);
    def.r#where = Where::Remote;
    DiscoveredCheck {
        name: slugify(line),
        def,
        source: Source::CiEntry,
        note: Some(Note::NotHere(NotHere::new(Why::Unclear, line))),
        origin: "config/ci.rb".to_string(),
    }
}

fn find(root: &Path) -> Result<Option<DiscoveredCheck>, DiscoverError> {
    // Emit `bin/ci` as written: controller ruling R10 has the pipeline run extensionless `#!`
    // scripts through Git-for-Windows `sh` on Windows. Only a repo that ships just
    // `bin/ci.cmd` gets that file, and only on Windows.
    if is_file(root, "bin/ci") {
        return Ok(Some(found(&["bin/ci"], "bin/ci")));
    }
    if cfg!(windows) && is_file(root, "bin/ci.cmd") {
        return Ok(Some(found(&["bin/ci.cmd"], "bin/ci.cmd")));
    }

    for makefile in ["Makefile", "makefile", "GNUmakefile"] {
        if let Some(text) = read_optional(root, makefile)?
            && defines_target(&text, "ci")
        {
            return Ok(Some(found(&["make", "ci"], &format!("{makefile}#ci"))));
        }
    }

    if let Some(text) = read_optional(root, "package.json")?
        && crate::scripts::package_scripts(&text, "package.json")?
            .iter()
            .any(|(name, _)| name == "ci")
    {
        let pm = package_manager(root);
        return Ok(Some(found(&[pm, "run", "ci"], "package.json#scripts.ci")));
    }

    for justfile in ["justfile", "Justfile", ".justfile"] {
        if let Some(text) = read_optional(root, justfile)?
            && defines_target(&text, "ci")
        {
            return Ok(Some(found(&["just", "ci"], &format!("{justfile}#ci"))));
        }
    }

    for mise in ["mise.toml", ".mise.toml"] {
        if let Some(text) = read_optional(root, mise)?
            && text.lines().any(|l| {
                let l = l.trim();
                l == "[tasks.ci]" || l.starts_with("tasks.ci ") || l.starts_with("tasks.ci=")
            })
        {
            return Ok(Some(found(
                &["mise", "run", "ci"],
                &format!("{mise}#tasks.ci"),
            )));
        }
    }
    Ok(None)
}

fn found(run: &[&str], origin: &str) -> DiscoveredCheck {
    DiscoveredCheck {
        name: "ci".to_string(),
        def: make_def(argv(run), false, CheckKind::Other),
        source: Source::CiEntry,
        note: None,
        origin: origin.to_string(),
    }
}
