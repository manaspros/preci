//! The variables that a check on a build host gets.
//!
//! This is a list of what may pass, not of what may not: a host's own environment can hold tokens
//! under any name.

use std::collections::BTreeMap;
use std::ffi::OsString;

/// Where things are on this computer, and who is logged in. No proxy settings, which can hold a
/// password, and no `SSH_AUTH_SOCK`, which is a login.
const MAY_PASS: &[&str] = &[
    // Every system.
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "LANG",
    "LANGUAGE",
    "TZ",
    "TMPDIR",
    "TEMP",
    "TMP",
    "XDG_CACHE_HOME",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_STATE_HOME",
    // Windows. Without some of these no program starts.
    "ALLUSERSPROFILE",
    "APPDATA",
    "COMMONPROGRAMFILES",
    "COMMONPROGRAMFILES(X86)",
    "COMMONPROGRAMW6432",
    "COMPUTERNAME",
    "COMSPEC",
    "HOMEDRIVE",
    "HOMEPATH",
    "LOCALAPPDATA",
    "NUMBER_OF_PROCESSORS",
    "OS",
    "PATHEXT",
    "PROCESSOR_ARCHITECTURE",
    "PROCESSOR_IDENTIFIER",
    "PROGRAMDATA",
    "PROGRAMFILES",
    "PROGRAMFILES(X86)",
    "PROGRAMW6432",
    "PUBLIC",
    "SYSTEMDRIVE",
    "SYSTEMROOT",
    "USERDOMAIN",
    "USERNAME",
    "USERPROFILE",
    "WINDIR",
    // Where toolchains are.
    "ANDROID_HOME",
    "ASDF_DATA_DIR",
    "CARGO_HOME",
    "DEVELOPER_DIR",
    "DOTNET_ROOT",
    "GOPATH",
    "GOROOT",
    "JAVA_HOME",
    "LD_LIBRARY_PATH",
    "MISE_DATA_DIR",
    "NVM_DIR",
    "PKG_CONFIG_PATH",
    "PNPM_HOME",
    "PYENV_ROOT",
    "RBENV_ROOT",
    "RUSTUP_HOME",
    "SDKROOT",
    "VOLTA_HOME",
];

/// `LC_ALL`, `LC_CTYPE` and so on.
const LOCALE: &str = "LC_";

/// A file with nothing in it.
pub(crate) const NOTHING: &str = if cfg!(windows) { "NUL" } else { "/dev/null" };

/// The whole environment of a check, from this process's own.
pub fn for_checks() -> BTreeMap<OsString, OsString> {
    for_checks_from(std::env::vars_os())
}

pub(crate) fn for_checks_from(
    all: impl Iterator<Item = (OsString, OsString)>,
) -> BTreeMap<OsString, OsString> {
    let mut env: BTreeMap<OsString, OsString> = all
        .filter(|(name, _)| name.to_str().is_some_and(may_pass))
        .collect();
    // git would otherwise find the credential helper of whoever runs the host.
    for (name, value) in [
        // A workflow on GitHub has it, and tools do other things then.
        ("CI", "true"),
        ("GIT_CONFIG_GLOBAL", NOTHING),
        ("GIT_CONFIG_NOSYSTEM", "1"),
        ("GIT_TERMINAL_PROMPT", "0"),
        ("GCM_INTERACTIVE", "never"),
    ] {
        env.insert(name.into(), value.into());
    }
    env
}

pub(crate) fn may_pass(name: &str) -> bool {
    // Windows has `Path` and `SystemRoot`, and means the same by any case.
    let name = match cfg!(windows) {
        true => name.to_ascii_uppercase(),
        false => name.to_string(),
    };
    name.starts_with(LOCALE) || MAY_PASS.contains(&name.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_listed_names_pass() {
        let given = [
            "PATH",
            "LC_ALL",
            "PRECI_CONFIG_DIR",
            "ANTHROPIC_API_KEY",
            "GH_TOKEN",
            "SSH_AUTH_SOCK",
            "GIT_ASKPASS",
            "GIT_CONFIG_PARAMETERS",
            "HTTPS_PROXY",
            "SOME_NAME_NOBODY_THOUGHT_OF",
        ];
        let env = for_checks_from(given.iter().map(|n| (OsString::from(n), "x".into())));
        let names: Vec<&str> = env.keys().filter_map(|n| n.to_str()).collect();
        assert_eq!(
            names,
            [
                "CI",
                "GCM_INTERACTIVE",
                "GIT_CONFIG_GLOBAL",
                "GIT_CONFIG_NOSYSTEM",
                "GIT_TERMINAL_PROMPT",
                "LC_ALL",
                "PATH"
            ]
        );
    }

    #[cfg(windows)]
    #[test]
    fn case_does_not_matter_on_windows() {
        let env = for_checks_from([("Path".into(), "x".into())].into_iter());
        assert!(env.contains_key(std::ffi::OsStr::new("Path")));
    }
}
