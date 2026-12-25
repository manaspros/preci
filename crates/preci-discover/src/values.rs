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

/// Whether the value looks like a key that opens something outside: it starts as the keys of a known
/// service do, or it is random and its variable is not about the project's own signatures.
///
/// A project's own secret, such as `JWT_SECRET`, opens nothing: the tests only sign with it.
pub(crate) fn real_key(name: &str, value: &str) -> bool {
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
