//! Keeps API keys out of everything an eval leaves behind. Tools print their settings and their
//! requests when they fail, and a log is read by agents.

use std::collections::BTreeMap;
use std::path::Path;

use crate::host::env::may_pass;

const HIDDEN: &[u8] = b"[hidden]";
/// Shorter values can't be keys, and hiding them would garble the text.
const MIN: usize = 8;
/// How the keys of Anthropic and OpenAI start, and how long they are at least. This finds a key
/// that the tool read from a file.
const PREFIX: &[u8] = b"sk-";
const MIN_TAIL: usize = 20;

pub(crate) struct Redactor {
    /// Longest first, so that a key inside another one doesn't leave a rest.
    secrets: Vec<Vec<u8>>,
}

impl Redactor {
    /// Hides the values in `env` and in this process's own variables. A secret can have any name, so
    /// only those that [`kind`] knows to be harmless stay readable.
    pub fn new(env: &BTreeMap<String, String>, more: Option<&str>) -> Redactor {
        let own = std::env::vars_os()
            .filter_map(|(k, v)| Some((k.into_string().ok()?, v.to_string_lossy().into_owned())));
        let set = env.iter().map(|(k, v)| (k.clone(), v.clone()));
        let mut found: Vec<String> = more.map(str::to_string).into_iter().collect();
        for (name, value) in own.chain(set) {
            found.extend(password(&value).map(str::to_string));
            match kind(&name) {
                Kind::Unknown if says_nothing(&value) => {}
                Kind::Secret | Kind::Unknown => found.extend(value.lines().map(str::to_string)),
                // `x-api-key: …`, `Authorization: Bearer …`
                Kind::Headers => found.extend(
                    value
                        .lines()
                        .filter_map(|l| Some(l.split_whitespace().last()?.to_string())),
                ),
                Kind::Harmless => {}
            }
        }
        let mut secrets: Vec<Vec<u8>> = found
            .iter()
            .map(|s| s.trim().as_bytes().to_vec())
            .filter(|s| s.len() >= MIN)
            .collect();
        secrets.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
        secrets.dedup();
        Redactor { secrets }
    }

    pub fn text(&self, text: &str) -> String {
        String::from_utf8_lossy(&self.bytes(text.as_bytes())).into_owned()
    }

    pub fn bytes(&self, text: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(text.len());
        let mut i = 0;
        while i < text.len() {
            let rest = &text[i..];
            let known = self.secrets.iter().find(|s| rest.starts_with(s));
            let starts_word = i == 0 || !text[i - 1].is_ascii_alphanumeric();
            match known
                .map(Vec::len)
                .or_else(|| looks_like_key(rest, starts_word))
            {
                Some(len) => {
                    out.extend_from_slice(HIDDEN);
                    i += len;
                }
                None => {
                    out.push(text[i]);
                    i += 1;
                }
            }
        }
        out
    }
}

fn looks_like_key(rest: &[u8], starts_word: bool) -> Option<usize> {
    let tail = rest.strip_prefix(PREFIX).filter(|_| starts_word)?;
    let len = tail
        .iter()
        .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        .count();
    (len >= MIN_TAIL).then_some(PREFIX.len() + len)
}

/// The password in the address `value`, as it is written there.
fn password(value: &str) -> Option<&str> {
    let (_, rest) = value.split_once("://")?;
    let authority = rest.split(['/', '?', '#']).next()?;
    let (login, _) = authority.rsplit_once('@')?;
    login.split_once(':').map(|(_, password)| password)
}

/// Whether `value` is no secret, whatever its name is. Any other word could be a password.
fn says_nothing(value: &str) -> bool {
    let value = value.trim();
    let is_place = |path: &Path| path.is_absolute() && path.exists();
    PLAIN_WORDS.contains(&value.to_ascii_lowercase().as_str())
        || is_place(Path::new(value))
        || is_bare_address(value)
}

/// An address of a host alone. A path can hold a secret, as those of webhooks do.
fn is_bare_address(value: &str) -> bool {
    let rest = ["http://", "https://"]
        .iter()
        .find_map(|scheme| value.strip_prefix(scheme));
    rest.is_some_and(|rest| {
        let host = rest.strip_suffix('/').unwrap_or(rest);
        !host.is_empty()
            && !host.contains(['/', '?', '#', '@', '\\'])
            && !host.contains(char::is_whitespace)
    })
}

/// What settings say, as far as it is long enough to be hidden.
const PLAIN_WORDS: &[&str] = &[
    "development",
    "disabled",
    "localhost",
    "production",
    "truecolor",
];

enum Kind {
    Secret,
    Headers,
    Harmless,
    Unknown,
}

/// Besides those that a build host passes on to its checks.
const HARMLESS: &[&str] = &[
    "APP_ENV",
    "CI",
    "COLORTERM",
    "EDITOR",
    "ENVIRONMENT",
    "HOSTNAME",
    "HOSTTYPE",
    "MACHTYPE",
    "MODEL",
    "MSYSTEM",
    "NO_PROXY",
    "NODE_ENV",
    "OLDPWD",
    "OSTYPE",
    "PAGER",
    "PSMODULEPATH",
    "PWD",
    "RACK_ENV",
    "RAILS_ENV",
    "RUST_LOG",
    "TERM",
    "TERM_PROGRAM",
    "VISUAL",
];
/// How the names of plain settings end, such as `ANTHROPIC_BASE_URL`.
const HARMLESS_ENDS: &[&str] = &[
    "_BASE_URL",
    "_MODEL",
    "_REGION",
    "_VERSION",
    "_LOG_LEVEL",
    "_TIMEOUT",
];
/// What cargo tells about a package, all of it from its `Cargo.toml`.
const CARGO_PACKAGE: &str = "CARGO_PKG_";

fn kind(name: &str) -> Kind {
    let name = name.to_ascii_uppercase();
    let has = |words: &[&str]| name.split('_').any(|part| words.contains(&part));
    if has(&["KEY", "APIKEY", "TOKEN", "SECRET", "PASSWORD"]) {
        Kind::Secret
    } else if has(&["HEADERS"]) {
        Kind::Headers
    } else if may_pass(&name)
        || name.starts_with(CARGO_PACKAGE)
        || HARMLESS.contains(&name.as_str())
        || HARMLESS_ENDS.iter().any(|end| name.ends_with(end))
    {
        Kind::Harmless
    } else {
        Kind::Unknown
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn with(pairs: &[(&str, &str)]) -> Redactor {
        let env = pairs.iter().map(|(k, v)| (k.to_string(), v.to_string()));
        Redactor::new(&env.collect(), Some("bearer-of-the-org"))
    }

    #[test]
    fn known_keys_are_hidden() {
        let r = with(&[
            ("ANTHROPIC_AUTH_TOKEN", "tok-12345678"),
            ("LONGER_KEY", "tok-12345678-and-more"),
            (
                "ANTHROPIC_CUSTOM_HEADERS",
                "x-team: a\nauthorization: Bearer abcdefgh1",
            ),
            ("MODEL", "a-plain-model-name"),
            ("SHORT_KEY", "a"),
        ]);
        assert_eq!(
            r.text("tok-12345678, tok-12345678-and-more; Bearer abcdefgh1 bearer-of-the-org"),
            "[hidden], [hidden]; Bearer [hidden] [hidden]"
        );
        assert_eq!(r.text("a-plain-model-name"), "a-plain-model-name");
    }

    #[test]
    fn values_under_any_name_are_hidden_but_logs_stay_readable() {
        // Not the folder of the crate: its name is the value of a variable that cargo-nextest sets
        // for tests, and the redactor reads the variables of this process too.
        let here = tempfile::tempdir().unwrap();
        let here = here.path();
        let here = here.to_str().unwrap();
        let r = with(&[
            ("GH_PAT", "ghp-12345678"),
            ("A_NAME_NOBODY_THOUGHT_OF", "abcdefgh1"),
            ("DATABASE_URL", "postgres://me:p4ssw0rd1@db.test/app"),
            ("ANTHROPIC_BASE_URL", "https://me:p4ssw0rd2@gate.test/v1"),
            ("NODE_ENV", "production"),
            ("SOME_FOLDER", here),
            ("SOME_SWITCH", "enabled"),
        ]);
        assert_eq!(
            r.text("ghp-12345678 abcdefgh1 postgres://me:p4ssw0rd1@db.test/app p4ssw0rd1"),
            "[hidden] [hidden] [hidden] [hidden]"
        );
        assert_eq!(
            r.text("no answer from https://me:p4ssw0rd2@gate.test/v1"),
            "no answer from https://me:[hidden]@gate.test/v1"
        );
        let plain = format!("production build enabled in {here}");
        assert_eq!(r.text(&plain), plain);
    }

    #[test]
    fn ordinary_values_stay_readable_under_any_name() {
        let r = with(&[
            ("SOME_STAGE", "production"),
            ("SOME_SERVICE", "https://api.example.test:8443/"),
            ("NO_PROXY", "intra.example.test"),
            ("CARGO_PKG_NAME", "some-package"),
        ]);
        let plain = "production https://api.example.test:8443/ intra.example.test some-package";
        assert_eq!(r.text(plain), plain);
    }

    #[test]
    fn what_could_be_a_secret_is_hidden_under_any_name() {
        for (name, value) in [
            // The name says that it is one.
            ("DEPLOY_TOKEN", "production"),
            // A word like any other, or a password.
            ("SOME_SETTING", "sunshine"),
            ("SOME_HOOK", "https://hooks.example.test/services/T0/B0/x1"),
            ("SOME_SITE", "https://me@example.test"),
            ("SOME_PLACE", "/no/such/folder/on/this/computer"),
        ] {
            assert_eq!(with(&[(name, value)]).text(value), "[hidden]", "{name}");
        }
    }

    #[test]
    fn unknown_provider_keys_are_hidden() {
        let r = with(&[]);
        assert_eq!(
            r.text("key=sk-proj-abcdefghijklmnop_1234, done"),
            "key=[hidden], done"
        );
        let words = "the risk-assessment-of-a-long-word and sk-short stay";
        assert_eq!(r.text(words), words);
    }
}
