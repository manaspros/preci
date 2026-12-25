//! The folders of the user that preci uses. Every crate asks here, so that one install never lands
//! in two places.
//!
//! On Windows `dirs` asks the system and ignores the environment, but `claude` and most other
//! programs go by `USERPROFILE`, `APPDATA` and `LOCALAPPDATA`. So these count first. Elsewhere
//! `dirs` reads the environment itself.

use std::path::PathBuf;

/// The folder a variable names. A relative one would mean another folder in every directory.
fn named(var: &str) -> Option<PathBuf> {
    let dir = PathBuf::from(std::env::var_os(var)?);
    dir.is_absolute().then_some(dir)
}

fn on_windows(var: &str) -> Option<PathBuf> {
    named(var).filter(|_| cfg!(windows))
}

/// The user's home folder: `USERPROFILE` on Windows and `HOME` elsewhere, then what the system
/// says. Debug builds (the tests) let `PRECI_HOME` replace it.
pub fn home_dir() -> Option<PathBuf> {
    #[cfg(debug_assertions)]
    if let Some(home) = std::env::var_os("PRECI_HOME").filter(|h| !h.is_empty()) {
        return Some(home.into());
    }
    let var = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    named(var).or_else(dirs::home_dir)
}

/// The user's home folder as the system knows it, whatever the environment says.
pub fn system_home_dir() -> Option<PathBuf> {
    #[cfg(debug_assertions)]
    if let Some(home) = std::env::var_os("PRECI_TEST_USER_HOME").filter(|h| !h.is_empty()) {
        return Some(home.into());
    }
    #[cfg(unix)]
    return nix::unistd::User::from_uid(nix::unistd::getuid())
        .ok()?
        .map(|user| user.dir);
    #[cfg(not(unix))]
    dirs::home_dir()
}

/// The home folder of whoever runs the tests, and `None` outside of them. The temporary folders of
/// Windows are in it, so what is there must not count for a test.
pub fn home_of_the_tester() -> Option<PathBuf> {
    let is_test = cfg!(debug_assertions) && std::env::var_os("PRECI_TEST_USER_HOME").is_some();
    is_test.then(dirs::home_dir)?
}

/// The name of the user as the system knows it.
#[cfg(unix)]
pub fn system_user_name() -> Option<String> {
    let user = nix::unistd::User::from_uid(nix::unistd::getuid()).ok()??;
    Some(user.name)
}

/// The config directory preci installs into (the manifest is `<config_dir>/preci/installed.json`).
///
/// This is `APPDATA` on Windows and `dirs::config_dir()` elsewhere, unless the environment
/// variable `PRECI_CONFIG_DIR` is set to a non-empty path, which replaces it. The override exists
/// so tests and sandboxes can point preci at a throwaway directory.
pub fn config_dir() -> Option<PathBuf> {
    match std::env::var_os("PRECI_CONFIG_DIR") {
        Some(dir) if !dir.is_empty() => Some(PathBuf::from(dir)),
        _ => on_windows("APPDATA").or_else(dirs::config_dir),
    }
}

/// The `APPDATA` folder of the user with this home folder. Debug builds with `PRECI_HOME` stay in it.
pub(crate) fn roaming(home: &std::path::Path) -> PathBuf {
    let moved = cfg!(debug_assertions) && std::env::var_os("PRECI_HOME").is_some();
    let named = named("APPDATA").filter(|_| !moved);
    named.unwrap_or_else(|| home.join("AppData").join("Roaming"))
}

/// The folder for files that can be made again: `LOCALAPPDATA` on Windows.
pub fn cache_dir() -> Option<PathBuf> {
    on_windows("LOCALAPPDATA").or_else(dirs::cache_dir)
}
