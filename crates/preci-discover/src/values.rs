//! What the value of a variable says: a dummy for the tests, or a key or a place that is real.

use crate::verdict::{listed, words_of};

/// `value` without the words that only say what it is not for: `test-secret-not-for-production`,
/// `never use in prod`. It takes a sentence. `non-production` can be the name of a real place.
pub(crate) fn without_denials(value: &str) -> String {
    const DENIES: &str = "not never no dont";
    const FILLS: &str = "for use used in a the real do be safe valid suitable";
    let words = words_of(value);
    let mut out: Vec<&str> = vec![];
    let mut i = 0;
    while i < words.len() {
        if listed(DENIES, &words[i]) {
            let fills = words[i + 1..].iter().take_while(|w| listed(FILLS, w));
            let fills = fills.count();
            if fills > 0 {
                // The word that is denied goes with them.
                i += fills + 2;
                continue;
            }
        }
        out.push(&words[i]);
        i += 1;
    }
    out.join(" ")
}

/// How the keys of known services start.
const STARTS: [&str; 19] = [
    "sk_live_",
    "rk_live_",
    "whsec_",
    "sk-ant-",
    "sk-proj-",
    "ghp_",
    "gho_",
    "ghs_",
    "ghu_",
    "github_pat_",
    "glpat-",
    "xoxb-",
    "xoxp-",
    "AKIA",
    "ASIA",
    "AIza",
    "npm_",
    "pypi-",
    "-----BEGIN",
];

/// `text` for the screen, an agent or a name: `STRIPE_KEY: sk_live_***`. Hidden is what follows a
/// name or an option for a secret or `Bearer`, the password in a URL, the keys of known services and
/// long random words. Characters that turn the text around or steer the terminal are named.
pub fn without_keys(text: &str) -> String {
    let text = without_passwords(&visible(text));
    let mut out = String::with_capacity(text.len());
    // The last word, and what stood between it and this one.
    let (mut name, mut between) = ("", String::new());
    let ends = |c: char| c.is_whitespace() || "\"'`=:,;(){}[]<>|&\\".contains(c);
    for piece in text.split_inclusive(ends) {
        let word = piece.trim_end_matches(ends);
        if !word.is_empty() {
            let hidden = belongs_to_a_secret(name, &between, word)
                || (between.contains(['=', ':']) && real_key(name, word));
            if hidden && known_key(word).is_none() {
                out.push_str("***");
            } else {
                out.push_str(&without_random(&without_known_keys(word), name));
            }
            name = word;
            between.clear();
        }
        let end = &piece[word.len()..];
        between.push_str(end);
        out.push_str(end);
    }
    out
}

/// Characters that nobody sees, but that change what is seen, as `<U+202E>`.
fn visible(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        let turns = matches!(c, '\u{61c}' | '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}'
            | '\u{2060}'..='\u{2069}' | '\u{feff}');
        if turns || (c.is_control() && !"\n\r\t".contains(c)) {
            out.push_str(&format!("<U+{:04X}>", u32::from(c)));
        } else {
            out.push(c);
        }
    }
    out
}

/// `https://user:***@host`
fn without_passwords(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find("://") {
        let (before, after) = rest.split_at(at + 3);
        out.push_str(before);
        let end = after.find(|c: char| c.is_whitespace() || "/\"'`?#".contains(c));
        let host = &after[..end.unwrap_or(after.len())];
        rest = after;
        if let Some((user, _)) = host.rsplit_once('@')
            && let Some((name, password)) = user.split_once(':')
            && !password.starts_with('$')
            && known_key(password).is_none()
        {
            out.push_str(name);
            out.push_str(":***");
            rest = &after[user.len()..];
        }
    }
    out + rest
}

/// Whether `word` is the value of a secret, by the word before it and what stands between them:
/// `--token x`, `PASSWORD=x`, `secret: "x"`, `Bearer x`.
fn belongs_to_a_secret(name: &str, between: &str, word: &str) -> bool {
    if word.starts_with(['$', '-', '*', '%']) || only_an_example(word) {
        return false;
    }
    let ended = between.contains(['\n', ',', ';', '|', '&', ')', '}', '>']);
    // Of an option the last word says what it takes: `--pass-with-no-tests` takes nothing.
    let last = words_of(name).pop().unwrap_or_default();
    let secret = match name.starts_with('-') {
        true => is_a_secret(&last),
        false => is_a_secret(name),
    };
    // `npm run token:check` is the name of a script.
    let part_of_a_name = between == ":" && !name.contains(|c: char| c.is_ascii_uppercase());
    let given = between.contains(['=', ':']) && !part_of_a_name;
    !ended && (name.eq_ignore_ascii_case("bearer") || (secret && (given || name.starts_with('-'))))
}

/// `test-secret-not-for-production`: words without a digit, one of which says that it is no secret.
fn only_an_example(value: &str) -> bool {
    let plain = |c: char| c.is_ascii_lowercase() || "-_.".contains(c);
    let says = |w: &str| {
        listed(
            "example fake dummy placeholder changeme test insecure sample",
            w,
        )
    };
    value.chars().all(plain) && value.split(['-', '_', '.']).any(says)
}

/// Hides letters and digits in a long and random mix. The hash of a commit or of a file is public.
fn without_random(word: &str, name: &str) -> String {
    let mut out = String::with_capacity(word.len());
    let mut rest = word;
    let part = |c: char| c.is_ascii_alphanumeric();
    while let Some(at) = rest.find(part) {
        let (before, after) = rest.split_at(at);
        out.push_str(before);
        let (run, more) = after.split_at(after.find(|c| !part(c)).unwrap_or(after.len()));
        let bytes = run.as_bytes();
        let changes = bytes.windows(2);
        let changes = changes.filter(|w| w[0].is_ascii_digit() != w[1].is_ascii_digit());
        let public = out.ends_with('@') || name.starts_with("sha");
        match run.len() >= 24 && changes.count() >= 5 && !public {
            true => out.push_str("***"),
            false => out.push_str(run),
        }
        rest = more;
    }
    out + rest
}

/// Where in a word a key of a known service stands: its start, the end of the known part, its end.
fn known_key(word: &str) -> Option<(usize, usize, usize)> {
    let part = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-';
    let found = STARTS.iter().flat_map(|start| {
        let places = word.match_indices(start);
        places.map(|(at, _)| (at, at + start.len()))
    });
    let mut keys = found.filter_map(|(at, known)| {
        let apart = !word[..at].ends_with(part);
        let end = word[at..].find(|c| !part(c)).map_or(word.len(), |n| at + n);
        let key = &word[at..end];
        // `npm_config_registry` is a name.
        let random = key.len() >= 16 && key.contains(|c: char| c.is_ascii_digit());
        (apart && random && !shown_as_an_example(key)).then_some((at, known, end))
    });
    keys.next()
}

fn without_known_keys(word: &str) -> String {
    let mut out = String::new();
    let mut rest = word;
    while let Some((_, known, end)) = known_key(rest) {
        out.push_str(&rest[..known]);
        out.push_str("***");
        rest = &rest[end..];
    }
    out + rest
}

/// Whether the value looks like a key that opens something outside: it starts as the keys of a known
/// service do, or it is random and its variable is not about the project's own signatures.
///
/// A project's own secret, such as `JWT_SECRET`, opens nothing: the tests only sign with it.
pub(crate) fn real_key(name: &str, value: &str) -> bool {
    const SECRETS: &str = "\
        token secret key pass password pat credential credentials apikey auth webhook";
    const OWN: &str = "\
        jwt session cookie auth nextauth authjs better app application encryption encrypt signing \
        sign hash salt csrf secret key base django flask laravel rails password pass hmac access \
        refresh private public test crypto iv next my user admin db database postgres mysql redis";
    // The form says what it is, whatever words stand in it. Only what the service itself has in its
    // documentation is none.
    if STARTS.iter().any(|s| value.starts_with(s)) && value.len() >= 16 {
        return !shown_as_an_example(value);
    }
    if says_dummy(value) {
        return false;
    }
    let has = |test: fn(&char) -> bool| value.chars().any(|c| test(&c));
    let random = value.len() >= 16
        && !value.contains([' ', '/'])
        && has(char::is_ascii_digit)
        && has(char::is_ascii_alphabetic);
    let long = value.len() >= 32 && !value.contains(' ') && has(char::is_ascii_digit);
    let name = words_of(name);
    (random || long)
        && name.iter().any(|w| listed(SECRETS, w))
        && !name.iter().all(|w| listed(OWN, w))
}

/// `AKIAIOSFODNN7EXAMPLE`, `ghp_xxxxxxxxxxxxxxxx`, `sk-ant-dummy-key-for-tests`: a word that says it
/// is no key stands apart in it or ends it.
fn shown_as_an_example(value: &str) -> bool {
    let lower = value.to_ascii_lowercase();
    let apart = lower.split(['-', '_', '.']).skip(1);
    let word = |w: &str| {
        listed(
            "example fake dummy placeholder changeme test tests testing sample insecure",
            w,
        )
    };
    lower.ends_with("example") || lower.contains("xxxx") || apart.into_iter().any(word)
}

/// Whether a variable holds a secret, by its name.
pub(crate) fn is_a_secret(name: &str) -> bool {
    const SECRETS: &str = "\
        token secret secrets key pass password passphrase pat credential credentials apikey salt";
    words_of(name).iter().any(|w| listed(SECRETS, w))
}

/// Whether the value itself says that it is none: `sk_test_dummy`, `AKIAIOSFODNN7EXAMPLE`.
fn says_dummy(value: &str) -> bool {
    let lower = value.to_ascii_lowercase();
    [
        "test",
        "fake",
        "dummy",
        "example",
        "placeholder",
        "changeme",
        "change-me",
        "localstack",
        "insecure",
        "sample",
        "not-a-real",
        "not-real",
        "xxxx",
    ]
    .iter()
    .any(|word| lower.contains(word))
}

/// `postgresql://user:pass@localhost:5432/dummy`: an address that is only there because a program
/// asks for one. No database of the user is called that.
pub(crate) fn dummy_store(value: &str) -> bool {
    let Some((_, rest)) = value.split_once("://") else {
        return false;
    };
    let Some((_, path)) = rest.split_once('/') else {
        return false;
    };
    let name = path.split('?').next().unwrap_or(path);
    listed(
        "dummy fake placeholder does_not_exist nonexistent unused not_used",
        &name.to_ascii_lowercase(),
    )
}

/// A token that only makes a step faster or sends its numbers somewhere. Without it the same check
/// runs.
pub(crate) fn only_helps(name: &str) -> bool {
    const NAMES: &str = "\
        TURBO_TOKEN TURBO_TEAM TURBO_TEAMID TURBO_API TURBO_REMOTE_CACHE_SIGNATURE_KEY \
        NX_CLOUD_ACCESS_TOKEN NX_CLOUD_AUTH_TOKEN NX_CLOUD_ID CODECOV_TOKEN COVERALLS_REPO_TOKEN \
        COVERALLS_TOKEN CC_TEST_REPORTER_ID SCCACHE_BUCKET SCCACHE_REGION SCCACHE_ENDPOINT \
        BUNDLEWATCH_GITHUB_TOKEN";
    listed(NAMES, name) || name.starts_with("TURBO_") || name.starts_with("CODECOV_")
}

#[cfg(test)]
mod tests {
    use super::without_keys;

    /// The keys are put together here, because GitHub's scanner refuses files that hold one.
    #[test]
    fn keys_are_cut_and_all_other_text_stays() {
        let known = ["ghp_", "16C7e42F292c6912E7710c838347"].concat();
        let random = ["a8Kx02mQpL5v", "Tz91RnYcW3eU"].concat();
        for (text, shown) in [
            (format!("A: {known} b"), "A: ghp_*** b".to_string()),
            (
                format!("git clone https://x:{known}@github.com/a/b"),
                "git clone https://x:ghp_***@github.com/a/b".into(),
            ),
            (
                format!("API_TOKEN=\"{random}\" jest"),
                "API_TOKEN=\"***\" jest".into(),
            ),
            (format!("API_TOKEN: {random}"), "API_TOKEN: ***".into()),
            (format!("node x.js {random}"), "node x.js ***".into()),
            ("x --token hunter2 y".into(), "x --token *** y".into()),
            ("x --api-key=hunter2 y".into(), "x --api-key=*** y".into()),
            (
                "DB_PASSWORD=hunter2 jest".into(),
                "DB_PASSWORD=*** jest".into(),
            ),
            (
                "curl -H \"Authorization: Bearer hunter2\"".into(),
                "curl -H \"Authorization: Bearer ***\"".into(),
            ),
            (
                "psql postgres://me:hunter2@db.acme.com/x".into(),
                "psql postgres://me:***@db.acme.com/x".into(),
            ),
            (
                "jest \u{202e}tset\u{1b}[2K".into(),
                "jest <U+202E>tset<U+001B>[2K".into(),
            ),
        ] {
            assert_eq!(without_keys(&text), shown);
        }
        for text in [
            "npm test -- --grep 'a: b'\n  echo é=…",
            "JWT_SECRET: test-secret-not-for-production",
            "KEY: ${{ secrets.STRIPE_KEY }}",
            "uses: actions/checkout@043fb46d1a93c77aae656e7c1c64a875d1fc6a0a",
            "npm_config_registry_of_the_project=x",
            "npm run token:check && jest --pass-with-no-tests src",
            "curl --token $TOKEN https://acme.com/a:b@c",
            "pytest -k testCalculatesTheBase64OfAllUsers",
        ] {
            assert_eq!(without_keys(text), text);
        }
    }
}
