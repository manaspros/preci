//! The repo's own CI entry point: `bin/ci`, `make ci`, `npm run ci`, `just ci`, `mise run ci`.
//!
//! The first one that exists wins and becomes a single check named `ci`, if all that it runs can run
//! here. Otherwise it is only offered, and the other places are looked at.

use std::path::Path;

use preci_core::config::{CheckKind, Where};

use crate::{
    DiscoverError, DiscoveredCheck, NotHere, Note, Source, argv, defines_target, infer_kind,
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
    let command = check.def.run.join(" ");
    let held = package::held_back(root, None, &command).or_else(|| {
        // The name of the entry point says enough. A step has to be known.
        let known = check.name == "ci" || verdict::judge(&command, None, false).is_ok();
        (!known).then(|| {
            let judged = verdict::judge(&command, None, false);
            judged.expect_err("just judged")
        })
    });
    if let Some(reason) = held {
        check.def.r#where = Where::Remote;
        // Hosted CI may not run it either, so nobody has to wait for it.
        check.note = Some(Note::NotHere(NotHere {
            is_check: false,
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
    let steps = text.lines().map(str::trim);
    let steps = steps.filter_map(|line| {
        let texts: Vec<&str> = line
            .strip_prefix("step ")?
            .split('"')
            .skip(1)
            .step_by(2)
            .collect();
        let [title, command @ ..] = &texts[..] else {
            return None;
        };
        let command = command.join(" ");
        let kind = infer_kind(&format!("{title} {command}"));
        (!command.is_empty()).then(|| DiscoveredCheck {
            name: slugify(title),
            def: make_def(vec![command], true, kind),
            source: Source::CiEntry,
            note: None,
            origin: FILE.to_string(),
        })
    });
    Ok(steps.collect())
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
