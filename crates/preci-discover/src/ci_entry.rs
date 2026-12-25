//! The repo's own CI entry point: `bin/ci`, `make ci`, `npm run ci`, `just ci`, `mise run ci`.
//!
//! The first one that exists wins and becomes a single check named `ci`, if all that it runs can run
//! here. Otherwise it is only offered, and the other places are looked at.

use std::path::Path;

use preci_core::config::{CheckKind, Where};

use crate::{
    DiscoverError, DiscoveredCheck, NotHere, Note, Source, argv, defines_target, is_file, make_def,
    package_manager, read_optional, shows,
};

pub(crate) fn discover(root: &Path) -> Result<Vec<DiscoveredCheck>, DiscoverError> {
    let Some(mut check) = find(root)? else {
        return Ok(vec![]);
    };
    if let Some(reason) = shows::held_back(root, None, &check.def.run.join(" ")) {
        check.def.r#where = Where::Remote;
        // Hosted CI may not run it either, so nobody has to wait for it.
        check.note = Some(Note::NotHere(NotHere {
            is_check: false,
            ..reason
        }));
    }
    Ok(vec![check])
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
