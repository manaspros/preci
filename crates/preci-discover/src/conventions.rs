//! Last resort: the standard test command of the language the repo is written in.

use std::path::Path;

use preci_core::config::CheckKind;

use crate::{DiscoverError, DiscoveredCheck, Source, argv, is_file, make_def, read_optional};

pub(crate) fn discover(root: &Path) -> Result<Vec<DiscoveredCheck>, DiscoverError> {
    let mut out = Vec::new();
    let mut add = |run: &[&str], origin: &str| {
        out.push(DiscoveredCheck {
            name: "test".to_string(),
            def: make_def(argv(run), false, CheckKind::Test),
            source: Source::Convention,
            note: None,
            origin: origin.to_string(),
        });
    };

    if is_file(root, "Cargo.toml") {
        add(&["cargo", "test"], "Cargo.toml");
    } else if is_file(root, "go.mod") {
        add(&["go", "test", "./..."], "go.mod");
    } else if let Some(origin) = pytest_marker(root)? {
        add(&["pytest"], origin);
    }
    Ok(out)
}

/// The file that tells us the repo uses pytest, if any.
fn pytest_marker(root: &Path) -> Result<Option<&'static str>, DiscoverError> {
    if is_file(root, "pytest.ini") {
        return Ok(Some("pytest.ini"));
    }
    for file in [
        "pyproject.toml",
        "setup.cfg",
        "tox.ini",
        "requirements.txt",
        "requirements-dev.txt",
    ] {
        if let Some(text) = read_optional(root, file)?
            && text.to_lowercase().contains("pytest")
        {
            return Ok(Some(file));
        }
    }
    Ok(None)
}
