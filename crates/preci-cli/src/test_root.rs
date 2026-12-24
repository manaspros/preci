//! Debug builds only: a preci started by a test must not touch the real home folder.
//!
//! `preci_testkit::sandboxed` sets `PRECI_TEST_ROOT`. When it is set, every folder outside the
//! repo that preci reads or writes has to be under it, or preci stops before doing anything.

use std::path::{Path, PathBuf};

use preci_agents::claude::registration::config_dir_var;

/// Not used by any other failure, so a test can tell this one apart.
const EXIT: i32 = 70;

/// Exit with an explanation when a folder preci would use is outside `PRECI_TEST_ROOT`.
pub(crate) fn check() {
    let Some(root) = set("PRECI_TEST_ROOT") else {
        return;
    };
    let root = resolve(&root);
    let folders = [
        ("home folder", crate::cmd::add::home_dir()),
        ("HOME", set("HOME")),
        ("USERPROFILE", set("USERPROFILE")),
        ("config folder", preci_agents::config_dir()),
        ("CLAUDE_CONFIG_DIR", config_dir_var().map(PathBuf::from)),
        ("CODEX_HOME", set("CODEX_HOME")),
        ("GROK_HOME", set("GROK_HOME")),
        ("QWEN_HOME", set("QWEN_HOME")),
    ];
    for (what, folder) in folders {
        let Some(folder) = folder else { continue };
        if !resolve(&folder).starts_with(&root) {
            eprintln!(
                "preci: a test started preci with its {what} at {}, outside the test folder {}. \
                 Nothing was read or written. Start preci with preci_testkit::preci_command(), \
                 and point its folders only at temp folders.",
                folder.display(),
                root.display()
            );
            std::process::exit(EXIT);
        }
    }
}

fn set(var: &str) -> Option<PathBuf> {
    let value = std::env::var_os(var).filter(|v| !v.is_empty())?;
    Some(value.into())
}

/// `path` without links and short names, as far as it exists.
fn resolve(path: &Path) -> PathBuf {
    let path = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    for dir in path.ancestors() {
        if let Ok(real) = dir.canonicalize() {
            return match path.strip_prefix(dir) {
                Ok(rest) if !rest.as_os_str().is_empty() => real.join(rest),
                _ => real,
            };
        }
    }
    path
}
