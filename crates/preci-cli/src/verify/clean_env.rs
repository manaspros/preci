//! What a check finds in its environment when it runs on a clean copy on this computer.
//!
//! The list of a build host ([`crate::host::env`]), and what a laptop needs on top of it to reach
//! the network and to find its caches. `HOME` stays the real one: rustup, Go, npm and others keep
//! toolchains and caches there. The settings in it that a variable can turn off are off.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use preci_core::config::CheckDef;

use crate::host::env::{NOTHING, for_checks_from, may_pass};

pub(super) type Env = BTreeMap<OsString, OsString>;

/// The way to the network, to services, and to what was downloaded before. A build host doesn't pass
/// the proxies, because they can hold its operator's password. Here it is the person's own.
const ON_A_LAPTOP: &[&str] = &[
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "ALL_PROXY",
    "NO_PROXY",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "NIX_SSL_CERT_FILE",
    "NODE_EXTRA_CA_CERTS",
    "REQUESTS_CA_BUNDLE",
    "CURL_CA_BUNDLE",
    "PIP_CERT",
    "CARGO_HTTP_CAINFO",
    "GIT_SSL_CAINFO",
    "DOCKER_HOST",
    "XDG_RUNTIME_DIR",
    "ANDROID_SDK_ROOT",
    "BUN_INSTALL",
    "COREPACK_HOME",
    "CYPRESS_CACHE_FOLDER",
    "DENO_DIR",
    "GOCACHE",
    "GOMODCACHE",
    "GRADLE_USER_HOME",
    "NPM_CONFIG_CACHE",
    "PIP_CACHE_DIR",
    "PLAYWRIGHT_BROWSERS_PATH",
    "UV_CACHE_DIR",
    "YARN_CACHE_FOLDER",
];

/// Logins and addresses for `setup`, which installs packages. A workflow gives them to its install
/// step, too. A name that ends in `_` stands for all that start with it.
const FOR_SETUP: &[&str] = &[
    "SSH_AUTH_SOCK",
    "GIT_SSH_COMMAND",
    "NODE_AUTH_TOKEN",
    "NPM_TOKEN",
    "PIP_INDEX_URL",
    "PIP_EXTRA_INDEX_URL",
    "UV_INDEX_",
    "POETRY_HTTP_BASIC_",
    "CARGO_REGISTRIES_",
    "CARGO_REGISTRY_",
    "BUNDLE_",
    "COMPOSER_AUTH",
    "GOPRIVATE",
    "GOPROXY",
    "GONOSUMDB",
];

/// A config file of the person, and the variable that names another one.
const SWITCHES: [&str; 2] = ["NPM_CONFIG_USERCONFIG", "PIP_CONFIG_FILE"];

/// The environments of one run on a clean copy.
#[derive(Debug, Clone)]
pub(crate) struct CleanEnv {
    pub checks: Env,
    pub setup: Env,
    /// Names of the variables here that the checks don't get.
    pub withheld: BTreeSet<String>,
}

impl CleanEnv {
    pub fn of_this_process() -> CleanEnv {
        let home = preci_agents::home_dir();
        let has_login = |name: &str| match name {
            "NPM_CONFIG_USERCONFIG" => home.as_ref().is_some_and(|h| logs_in(&h.join(".npmrc"))),
            _ => home
                .as_ref()
                .is_some_and(|h| pip_files(h).iter().any(|f| logs_in(f))),
        };
        from(std::env::vars_os().collect(), &has_login)
    }

    /// The names that `texts` mention, of variables that the checks didn't get. Never a value.
    pub fn missed<'a>(&self, texts: impl IntoIterator<Item = &'a str>) -> BTreeSet<String> {
        let mut found = BTreeSet::new();
        for text in texts {
            let words = text.split(|c: char| !c.is_ascii_alphanumeric() && c != '_');
            let named = words.filter(|w| w.len() > 2 && self.withheld.contains(*w));
            found.extend(named.map(str::to_string));
        }
        found
    }
}

fn is_listed(name: &str, list: &[&str]) -> bool {
    // Some tools read the proxies and npm its settings in lower case, on every system.
    let name = name.to_ascii_uppercase();
    list.iter().any(|entry| match entry.strip_suffix('_') {
        Some(_) => name.starts_with(entry),
        None => name == *entry,
    })
}

fn from(all: Env, has_login: &dyn Fn(&str) -> bool) -> CleanEnv {
    let mut checks = for_checks_from(all.clone().into_iter());
    let mut setup = Env::new();
    let mut withheld = BTreeSet::new();
    for (name, value) in all {
        let Some(text) = name.to_str().map(str::to_string) else {
            continue;
        };
        if is_listed(&text, ON_A_LAPTOP) {
            checks.insert(name, value);
        } else if !may_pass(&text) {
            if is_listed(&text, FOR_SETUP) {
                setup.insert(name, value);
            }
            withheld.insert(text);
        }
    }
    for name in SWITCHES {
        checks.insert(name.into(), NOTHING.into());
    }
    let mut base = checks.clone();
    // `setup` logs in to registries and private repos, and the logins are in these files.
    for name in ["GIT_CONFIG_GLOBAL", "GIT_CONFIG_NOSYSTEM"] {
        base.remove(std::ffi::OsStr::new(name));
    }
    for name in SWITCHES.into_iter().filter(|name| has_login(name)) {
        base.remove(std::ffi::OsStr::new(name));
    }
    base.extend(setup);
    CleanEnv {
        checks,
        setup: base,
        withheld,
    }
}

fn pip_files(home: &Path) -> Vec<PathBuf> {
    let mut files = vec![
        home.join(".pip").join("pip.conf"),
        home.join(".config").join("pip").join("pip.conf"),
        home.join("pip").join("pip.ini"),
        home.join("Library/Application Support/pip/pip.conf"),
    ];
    if let Some(dir) = std::env::var_os("APPDATA") {
        files.push(Path::new(&dir).join("pip").join("pip.ini"));
    }
    files
}

/// Whether the config of npm or pip at `path` says where packages come from or who asks for them.
/// Without that, all it can do is make an install work here that fails elsewhere.
fn logs_in(path: &Path) -> bool {
    std::fs::read_to_string(path).is_ok_and(|text| has_address(&text))
}

fn has_address(text: &str) -> bool {
    text.lines().any(|line| {
        let key = line.split('=').next().unwrap_or_default().trim();
        let key = key.to_ascii_lowercase();
        !key.starts_with(['#', ';'])
            && line.contains('=')
            && [
                "registry",
                "_auth",
                "_authtoken",
                "_password",
                "index-url",
                "find-links",
                "proxy",
                "cafile",
                "cert",
                "trusted-host",
            ]
            .iter()
            .any(|end| key.ends_with(end))
    })
}

/// What a tool in the clean copy `dir` still finds in the folders above it or in the home folder, and
/// no variable can turn off. `has` says whether the commit has a file of that name.
pub(super) fn still_seen(dir: &Path, has: &dyn Fn(&str) -> bool) -> Vec<PathBuf> {
    let mut places = Vec::new();
    let above = || dir.ancestors().skip(1);
    if has("Cargo.toml") {
        let home = std::env::var_os("CARGO_HOME").map(PathBuf::from);
        let homes = home
            .into_iter()
            .chain(above().map(|dir| dir.join(".cargo")));
        places.extend(homes.flat_map(|dir| [dir.join("config.toml"), dir.join("config")]));
    }
    if has("package.json") {
        places.extend(above().map(|dir| dir.join("node_modules")));
    }
    let mut found: Vec<PathBuf> = Vec::new();
    for place in places {
        if place.exists() && !found.contains(&place) {
            found.push(place);
        }
    }
    found
}

/// All that a person wrote about the command of `def`.
pub(crate) fn command_text(def: &CheckDef) -> String {
    let env = def
        .env
        .iter()
        .map(|(name, value)| format!("{name}={value}"));
    let words = def.run.iter().cloned().chain(env);
    words.collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(names: &[&str]) -> Env {
        names.iter().map(|n| (n.into(), "secret".into())).collect()
    }

    fn has(env: &Env, name: &str) -> bool {
        env.contains_key(std::ffi::OsStr::new(name))
    }

    #[test]
    fn a_check_gets_the_way_out_and_no_login() {
        let given = [
            "PATH",
            "https_proxy",
            "GOMODCACHE",
            "NPM_TOKEN",
            "SSH_AUTH_SOCK",
            "MY_LAPTOP_VAR",
        ];
        let clean = from(env(&given), &|_| false);
        for name in ["PATH", "https_proxy", "GOMODCACHE", "CI", "PIP_CONFIG_FILE"] {
            assert!(has(&clean.checks, name), "{name}");
        }
        for name in ["NPM_TOKEN", "SSH_AUTH_SOCK", "MY_LAPTOP_VAR"] {
            assert!(!has(&clean.checks, name), "{name}");
            assert!(clean.withheld.contains(name), "{name}");
        }
        assert!(has(&clean.setup, "NPM_TOKEN") && has(&clean.setup, "SSH_AUTH_SOCK"));
        assert!(!has(&clean.setup, "MY_LAPTOP_VAR"));
    }

    #[test]
    fn setup_reads_a_config_only_for_a_login() {
        let with = from(env(&[]), &|name| name == "NPM_CONFIG_USERCONFIG");
        assert!(!has(&with.setup, "NPM_CONFIG_USERCONFIG"));
        assert!(has(&with.setup, "PIP_CONFIG_FILE"));
        assert!(!has(&with.setup, "GIT_CONFIG_GLOBAL"));
        assert!(has(&with.checks, "NPM_CONFIG_USERCONFIG"));
        assert!(has(&with.checks, "GIT_CONFIG_GLOBAL"));
    }

    #[test]
    fn an_address_or_a_login_is_told_from_a_taste() {
        assert!(has_address("//npm.acme.dev/:_authToken=abc\n"));
        assert!(has_address("@acme:registry=https://npm.acme.dev\n"));
        assert!(has_address("[global]\nindex-url = https://pypi.acme.dev\n"));
        assert!(!has_address("legacy-peer-deps=true\nsave-exact=true\n"));
        assert!(!has_address("# registry=https://npm.acme.dev\n"));
    }

    #[test]
    fn only_whole_names_that_were_there_are_named() {
        let clean = from(env(&["MY_LAPTOP_VAR", "TERM"]), &|_| false);
        let said = clean.missed(["Error: MY_LAPTOP_VAR is not set, TERMINAL gone, OTHER_VAR"]);
        assert_eq!(said.into_iter().collect::<Vec<_>>(), ["MY_LAPTOP_VAR"]);
    }

    #[test]
    fn what_is_above_the_copy_is_found() {
        let tmp = tempfile::tempdir().unwrap();
        let copy = tmp.path().join("a").join("copy");
        std::fs::create_dir_all(&copy).unwrap();
        std::fs::create_dir(tmp.path().join("node_modules")).unwrap();
        let seen = still_seen(&copy, &|name| name == "package.json");
        assert!(seen.contains(&tmp.path().join("node_modules")), "{seen:?}");
        let seen = still_seen(&copy, &|_| false);
        assert!(seen.is_empty(), "{seen:?}");
    }
}
