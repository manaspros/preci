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

/// `text` for the screen, an agent or a name: `STRIPE_KEY: sk_live_***`. A key that a workflow or a
/// script holds is not shown whole.
pub fn without_keys(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    // The last word, and whether a `=` or `:` came after it.
    let (mut name, mut names) = ("", false);
    let ends = |c: char| c.is_whitespace() || "\"'`=:,;(){}[]<>|&\\".contains(c);
    for piece in text.split_inclusive(ends) {
        let word = piece.trim_end_matches(ends);
        if !word.is_empty() {
            if names && real_key(name, word) && known_key(word).is_none() {
                out.push_str("***");
            } else {
                out.push_str(&without_known_keys(word));
            }
            (name, names) = (word, false);
        }
        let end = &piece[word.len()..];
        names |= end.contains(['=', ':']);
        names &= !end.contains(['\n', ',', ';', '|', '&']);
        out.push_str(end);
    }
    out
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
        ] {
            assert_eq!(without_keys(&text), shown);
        }
        for text in [
            "npm test -- --grep 'a: b'\n  echo é=…",
            "JWT_SECRET: test-secret-not-for-production",
            "KEY: ${{ secrets.STRIPE_KEY }}",
            "uses: actions/checkout@043fb46d1a93c77aae656e7c1c64a875d1fc6a0a",
            "npm_config_registry_of_the_project=x",
        ] {
            assert_eq!(without_keys(text), text);
        }
    }
}
