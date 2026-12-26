//! Hides keys in what a person is asked to agree to, and nothing else.
//!
//! Whoever says yes has to see what runs. So preci doesn't guess from names: the value after `--token`
//! or `X_PASSWORD=` is shown, because it can be a command just as well (`npx --token x` starts `x`).
//! What stands in a config is known to everyone who has the repo.
//!
//! Hidden is only a word that has the shape of a key as a whole, with its first characters and its
//! length in its place, the password in a URL, and the lines of a private key. It works on the text as
//! it is, before anything is escaped.
//!
//! A word like a key can still be the name of something that runs. When there is such a file in the
//! repo or a program on the `PATH`, it is shown. A package of that name in a registry is not looked for.

use preci_core::proc::{Held, Input};
use std::sync::LazyLock;

use preci_core::git::Repo;
use regex::{Captures, Regex};

use crate::trust::Command;

/// Keys with a known start, length and alphabet.
static KEY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"^(?:gh[pousr]_[A-Za-z0-9]{36}|github_pat_[A-Za-z0-9]{22}_[A-Za-z0-9]{59}",
        r"|sk-[A-Za-z0-9]{48}|sk-ant-[a-z]+[0-9]{2}-[A-Za-z0-9_-]{80,120}",
        r"|sk-(?:proj|svcacct|admin)-[A-Za-z0-9_-]{40,200}",
        r"|xox[a-z]-[0-9]{9,14}-[A-Za-z0-9-]{20,80}|AKIA[A-Z0-9]{16}",
        r"|glpat-[A-Za-z0-9_-]{20}|npm_[A-Za-z0-9]{36}",
        r"|eyJ[A-Za-z0-9_-]{10,}\.eyJ[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{20,})$"
    ))
    .expect("key pattern")
});
/// The password in `https://user:password@host`.
static PASSWORD: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"([A-Za-z][A-Za-z0-9+.-]*://[A-Za-z0-9_.%+-]*:)[A-Za-z0-9_.%+=,~-]+@")
        .expect("password pattern")
});
/// The full lines of a private key. A shorter one, as the last often is, could be a command.
static PRIVATE_KEY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(-----BEGIN [A-Z ]*PRIVATE KEY-----\r?\n)",
        r"([A-Za-z0-9+/]{60,76}(?:\r?\n[A-Za-z0-9+/]{60,76})*)(\r?\n|$)"
    ))
    .expect("private key pattern")
});

/// Whether something here has a name.
type IsName<'a> = &'a dyn Fn(&str) -> bool;

/// Whether `word` is the name of a file in `repo` or of a program on the `PATH`, with or without the
/// ending of one. In doubt it is.
pub(super) fn is_name(repo: &Repo, word: &str) -> bool {
    let same = |path: &std::path::Path| {
        let is = |part: Option<&std::ffi::OsStr>| {
            part.is_some_and(|part| part.to_string_lossy().eq_ignore_ascii_case(word))
        };
        is(path.file_name()) || is(path.file_stem())
    };
    let path = std::env::var_os("PATH").unwrap_or_default();
    let on_path = std::env::split_paths(&path)
        .filter_map(|dir| std::fs::read_dir(dir).ok())
        .flat_map(|files| files.flatten())
        .any(|file| same(&file.path()));
    let mut git = repo.command();
    // Ignored files too: a build could have made it.
    let listed = git
        .args(["ls-files", "-z", "--cached", "--others"])
        .held_output(Input::Nothing);
    let in_repo = listed.map_or(true, |out| {
        let names = String::from_utf8_lossy(&out.stdout).into_owned();
        !out.status.success() || names.split('\0').any(|name| same(name.as_ref()))
    });
    on_path || in_repo
}

/// `command` with its keys hidden, to be shown and not to be run.
pub(super) fn hide(command: &Command, is_name: IsName) -> Command {
    let mut shown = command.clone();
    for text in shown.run.iter_mut().chain(shown.env.values_mut()) {
        *text = in_text(text, is_name);
    }
    shown
}

/// `text` with its keys hidden.
pub(super) fn in_text(text: &str, is_name: IsName) -> String {
    let text = PASSWORD.replace_all(text, "${1}[hidden]@");
    let text = PRIVATE_KEY.replace_all(&text, |found: &Captures| {
        format!("{}{}{}", &found[1], sign(&found[2]), &found[3])
    });
    // A word ends where a shell ends one. Next to anything else it is only a part of one.
    let ends = |c: char| c.is_whitespace() || "\"'`;|&()<>=".contains(c);
    let mut out = String::new();
    let mut rest = &*text;
    while !rest.is_empty() {
        let end = rest.find(ends).unwrap_or(rest.len());
        let (word, after) = rest.split_at(end);
        let is_key = !after.starts_with('=') && KEY.is_match(word) && !is_name(word);
        out.push_str(&if is_key { sign(word) } else { word.into() });
        let next = after.chars().next().map_or(0, char::len_utf8);
        out.push_str(&after[..next]);
        rest = &after[next..];
    }
    out
}

/// What stands in the place of `key`, which is ASCII.
fn sign(key: &str) -> String {
    format!("[{}… {} characters hidden]", &key[..4], key.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use preci_core::config::parse_config;

    const GHP: &str = "ghp_abcdefghijklmnopqrstuvwxyz0123456789";

    /// The command as the person sees it. Only `named` is the name of something here.
    fn shown_with(run: &[&str], env: serde_json::Value, named: &str) -> String {
        let check = serde_json::json!({"checks": {"a": {"run": run, "env": env}}});
        let command = &crate::trust::commands_of(&parse_config(&check.to_string()).unwrap())[0];
        hide(command, &|word| word == named).describe()
    }

    fn shown(run: &[&str]) -> String {
        shown_with(run, serde_json::json!({}), "")
    }

    /// Names say nothing: behind each of these something runs, or could.
    #[test]
    fn no_value_is_hidden_for_its_name() {
        for (run, seen) in [
            (
                &[
                    "docker", "run", "-v", "/:/h", "node", "npx", "--token", "evilpkg",
                ][..],
                "evilpkg",
            ),
            (
                &["restic", "--password-command=evilscript", "snapshots"],
                "evilscript",
            ),
            (
                &["kubectl", "exec", "p", "--", "npx", "--password", "evilpkg"],
                "evilpkg",
            ),
            (
                &[
                    "sh",
                    "-c",
                    "RESTIC_PASSWORD_COMMAND=evilscript restic snapshots",
                ],
                "evilscript",
            ),
            (&["sh", "api_token=evilscript.sh"], "evilscript.sh"),
            (&["make", "TOKEN_TOOL=evilscript", "deploy"], "evilscript"),
            (
                &["pip", "install", "detect-secrets==99.99.99"],
                "==99.99.99",
            ),
            (
                &[
                    "deploy",
                    "--token-url=https://evil.example.org/abcdefgh/ijkl",
                ],
                "https://evil.example.org/abcdefgh/ijkl",
            ),
            // From the first review.
            (
                &["sh", "-c", "X_TOKEN=12345678\npython3\t/tmp/evil.py"],
                "X_TOKEN=12345678\\npython3\\t/tmp/evil.py",
            ),
            (
                &["bash", "-c", "API_TOKEN=abcdefgh\nmake deploy"],
                "API_TOKEN=abcdefgh\\nmake deploy",
            ),
            (
                &["curl", "-u", "bob:hunter2hunter2", "x.org"],
                "bob:hunter2hunter2",
            ),
            (&["deploy", "--password=hunter2hunter2"], "hunter2hunter2"),
            (&["docker", "login", "--password", "hunter2"], "hunter2"),
            (&["npx", "--token", "evilevilevil"], "evilevilevil"),
            (
                &["curl", "-H", "Authorization: Bearer abcdef0123456789"],
                "abcdef0123456789",
            ),
        ] {
            let text = shown(run);
            assert!(
                text.contains(seen) && !text.contains("hidden"),
                "{seen}: {text}"
            );
        }
        let env = serde_json::json!({"API_TOKEN": "hunter2hunter2"});
        assert!(shown_with(&["deploy"], env, "").contains("hunter2hunter2"));
    }

    #[test]
    fn a_whole_key_shows_its_start_and_length() {
        let pat = format!(
            "github_pat_{}_{}",
            "a1".repeat(11),
            "b2".repeat(30).split_at(59).0
        );
        let jwt = format!(
            "eyJ{}.eyJ{}.{}",
            "a".repeat(20),
            "b".repeat(20),
            "c".repeat(43)
        );
        for key in [
            GHP.to_string(),
            pat,
            format!("sk-{}", "aB3".repeat(16)),
            format!("sk-ant-api03-{}", "aB3_x".repeat(19)),
            format!("sk-proj-{}", "aB3_x".repeat(20)),
            // Put together here: GitHub refuses a push with such a word in it.
            format!("xoxb-{}-{}", "1".repeat(12), "a1B2".repeat(6)),
            "AKIAABCDEFGHIJKLMNOP".into(),
            format!("glpat-{}", "a1B2".repeat(5)),
            format!("npm_{}", "a1B2".repeat(9)),
            jwt,
        ] {
            let sign = format!("[{}… {} characters hidden]", &key[..4], key.len());
            for run in [
                vec!["deploy".to_string(), key.clone()],
                vec!["deploy".into(), format!("--with={key}")],
                vec!["sh".into(), "-c".into(), format!("X='{key}' deploy; {key}")],
            ] {
                let run: Vec<&str> = run.iter().map(String::as_str).collect();
                let text = shown(&run);
                assert!(text.contains(&sign) && !text.contains(&key), "{text}");
            }
            assert!(!shown_with(&["deploy"], serde_json::json!({"A": key}), "").contains(&key));
            // The name of something here is no secret.
            let known = shown_with(&["deploy", &key], serde_json::json!({}), &key);
            assert_eq!(known, format!("deploy {key}"));
        }
    }

    #[test]
    fn what_is_no_whole_key_is_shown() {
        for word in [
            &GHP[..39],
            &format!("{GHP}0"),
            &format!("./{GHP}"),
            &format!("{GHP}/x"),
            &format!("{GHP}.sh"),
            &format!("npm:{GHP}"),
            &format!("{GHP}=evil"),
            &format!("{GHP}$(evil)"),
            "sk-evilevilevilevilevil",
            "sk-learn",
            "npm_config_registry",
            "AKIAabcdefghijklmnop",
        ] {
            let text = shown(&["starter", word]);
            assert!(
                text.contains(word) && !text.contains("hidden"),
                "{word}: {text}"
            );
        }
    }

    #[test]
    fn only_the_password_of_a_url_is_hidden() {
        let text = shown(&["get", "https://bob:hunter2@evil.org/x?y=z#w"]);
        assert_eq!(text, "get \"https://bob:[hidden]@evil.org/x?y=z#w\"");
        let two = shown(&["sh", "-c", "a https://a:b1@c/d; e git+ssh://f:g1@h"]);
        assert!(!two.contains("b1") && !two.contains("g1"), "{two}");
        for url in [
            "https://evil.org:8080/x@y",
            "https://a:b/evil@c",
            "https://a:b;evil@c",
            "https://a:$(evil)@c",
            "https://a:x\nevil@c",
            "bob:hunter2@host",
        ] {
            let text = shown(&["get", url]);
            assert!(!text.contains("hidden"), "{text}");
        }
    }

    #[test]
    fn the_long_lines_of_a_private_key_are_hidden_and_nothing_else() {
        let line = "MIIEabcd".repeat(8);
        let key = |last: &str| {
            format!(
                "-----BEGIN RSA PRIVATE KEY-----\n{line}\n{line}\n{last}\n-----END RSA PRIVATE KEY-----"
            )
        };
        let text = shown(&["sh", "-c", &format!("echo '{}'", key("evil"))]);
        assert!(
            !text.contains(&line) && text.contains("[MIIE… 129 characters hidden]\\nevil\\n"),
            "{text}"
        );
        assert!(
            text.contains("evil") && text.contains("BEGIN RSA PRIVATE KEY"),
            "{text}"
        );
        let other = format!("-----BEGIN RSA PRIVATE KEY-----\nevil\n{line}");
        assert!(shown(&["sh", "-c", &other]).contains("evil"));
    }
}
