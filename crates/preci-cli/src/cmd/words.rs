//! What a permission rule can be about in the words of `preci -- <command>`.
//!
//! These are the real words, after every shell. So nothing is read cleverly here: a command inside
//! of the command is looked at when it is as plain as can be, and any other one is a doubt.

use std::path::Path;

use preci_discover::typed::{self, Syntax};

#[derive(Debug, Default)]
pub(super) struct Look {
    /// The command, in the ways that a rule can name it.
    pub whole: Vec<String>,
    /// What stands further inside, such as `npm test` in `timeout 60 npm test`.
    pub inside: Vec<String>,
    /// It starts something that is not certain from its words.
    pub unsure: bool,
}

/// They start the program that is named in their words.
const PASS_ON: [&str; 21] = [
    "env",
    "nohup",
    "nice",
    "ionice",
    "time",
    "timeout",
    "stdbuf",
    "setsid",
    "sudo",
    "doas",
    "winpty",
    "command",
    "exec",
    "busybox",
    "chrt",
    "taskset",
    "caffeinate",
    "unbuffer",
    "npx",
    "bunx",
    "preci",
];

/// What they start comes from elsewhere, or their words are read once more.
const NEVER_CERTAIN: [&str; 9] = [
    "xargs",
    "parallel",
    "su",
    "runuser",
    "script",
    "flock",
    "watch",
    "osascript",
    "expect",
];

const SHELLS: [&str; 11] = [
    "sh", "bash", "zsh", "dash", "ash", "ksh", "mksh", "fish", "csh", "tcsh", "nu",
];

/// Programs that take code: the letters of the short options for it, and of those with a value.
const LANGUAGES: [(&str, &str, &str); 14] = [
    ("python", "c", "WX"),
    ("py", "c", "WX"),
    ("pypy", "c", "WX"),
    ("node", "ep", "rC"),
    ("nodejs", "ep", "rC"),
    ("bun", "ep", "r"),
    ("deno", "", ""),
    ("perl", "eE", "I"),
    ("ruby", "e", "rI"),
    ("php", "rBRE", "dc"),
    ("lua", "e", "l"),
    ("rscript", "e", ""),
    ("env", "S", "uC"),
    ("npx", "c", "pw"),
];

const DEEPEST: usize = 6;

pub(super) fn look(words: &[String]) -> Look {
    let mut look = Look::default();
    add(words, 0, &mut look);
    look
}

fn add(words: &[String], depth: usize, look: &mut Look) {
    if depth > DEEPEST {
        look.unsure = true;
        return;
    }
    for start in 0..words.len() {
        let mut rest = words[start..].to_vec();
        let forms = if depth + start == 0 {
            &mut look.whole
        } else {
            &mut look.inside
        };
        forms.push(rest.join(" "));
        rest[0] = program_of(&rest[0]);
        forms.push(rest.join(" "));
    }
    // `npx -c "npm test"`, `concurrently "npm test"`: one word that is a command.
    for word in words
        .iter()
        .skip(1)
        .filter(|w| w.contains(char::is_whitespace))
    {
        if let Some(inner) = typed::one_command(word, Syntax::Posix) {
            add(&inner, depth + 1, look);
        }
    }
    let mut passed_on = true;
    for (at, word) in words.iter().enumerate() {
        let name = program_of(word);
        match inner(&name, &words[at + 1..], passed_on) {
            Inner::None => {}
            Inner::Command(inner) => add(&inner, depth + 1, look),
            Inner::Unsure => look.unsure = true,
        }
        passed_on &= PASS_ON.contains(&name.as_str()) || at > 0;
    }
}

enum Inner {
    None,
    Command(Vec<String>),
    Unsure,
}

/// What the program `name` starts with these words. When it isn't `sure` that `name` is a program and
/// no other word, only an option for code counts.
fn inner(name: &str, after: &[String], sure: bool) -> Inner {
    let inner = if SHELLS.contains(&name) {
        shell(after)
    } else if name == "cmd" {
        cmd(after)
    } else if ["powershell", "pwsh"].contains(&name) {
        powershell(after)
    } else if sure && NEVER_CERTAIN.contains(&name) {
        Inner::Unsure
    } else {
        language(name, after, sure)
    };
    match inner {
        Inner::Unsure if !sure && !after.iter().any(|w| is_short(w, "cC") || w == "/c") => {
            Inner::None
        }
        inner => inner,
    }
}

fn plain(code: &str, syntax: Syntax) -> Inner {
    match typed::one_command(code, syntax) {
        Some(words) => Inner::Command(words),
        None => Inner::Unsure,
    }
}

fn shell(after: &[String]) -> Inner {
    let mut words = after.iter();
    while let Some(word) = words.next() {
        match word.as_str() {
            "--login" | "--noprofile" | "--norc" => {}
            "--version" | "--help" => return Inner::None,
            // One more option in front of the code, or the value of another one, is a doubt.
            _ if is_short(word, "cC") => {
                return match words.next().filter(|w| !w.starts_with(['-', '+'])) {
                    // `-C` is for fish, and more can follow it.
                    Some(code) if !word.contains(['o', 'O', 'C']) => plain(code, Syntax::Posix),
                    _ => Inner::Unsure,
                };
            }
            _ if word.starts_with(['-', '+']) => {
                if word.starts_with("--") || word.contains(['o', 'O', 's']) || word == "-" {
                    return Inner::Unsure;
                }
            }
            // A script. What is in it, nobody sees without preci either.
            _ => {
                return if is_input(word) {
                    Inner::Unsure
                } else {
                    Inner::None
                };
            }
        }
    }
    // It reads its commands from its input.
    Inner::Unsure
}

fn cmd(after: &[String]) -> Inner {
    let starts = |w: &String| {
        let w = w.to_lowercase();
        ["/c", "/k", "/r"].iter().any(|flag| w.starts_with(flag))
    };
    let Some(at) = after.iter().position(starts) else {
        return Inner::Unsure;
    };
    let code = format!("{} {}", &after[at][2..], after[at + 1..].join(" "));
    let fine = |c: char| c.is_ascii_alphanumeric() || " _-./:\\".contains(c);
    match after[..at].iter().all(|w| w.starts_with('/')) && code.chars().all(fine) {
        true => Inner::Command(
            code.split(' ')
                .filter(|w| !w.is_empty())
                .map(String::from)
                .collect(),
        ),
        false => Inner::Unsure,
    }
}

fn powershell(after: &[String]) -> Inner {
    let mut words = after.iter().map(|w| w.to_lowercase()).enumerate();
    while let Some((at, word)) = words.next() {
        match word.as_str() {
            "-noprofile" | "-nop" | "-noninteractive" | "-nologo" => {}
            "-executionpolicy" | "-ep" => drop(words.next()),
            "-file" | "-f" | "-version" | "-help" => return Inner::None,
            "-command" | "-c" => return plain(&after[at + 1..].join(" "), Syntax::PowerShell),
            _ => break,
        }
    }
    Inner::Unsure
}

fn language(name: &str, after: &[String], sure: bool) -> Inner {
    // `python3.12` and `perl5`.
    let name = name.trim_end_matches(|c: char| c.is_ascii_digit() || c == '.');
    let Some((name, code, values)) = LANGUAGES.iter().find(|(n, _, _)| *n == name) else {
        return Inner::None;
    };
    const LONG: [&str; 5] = ["--eval", "--print", "--call", "--split-string", "--run"];
    let passes_on = PASS_ON.contains(name);
    let mut words = after.iter();
    while let Some(word) = words.next() {
        if is_short(word, code) || LONG.iter().any(|long| word.starts_with(long)) {
            return Inner::Unsure;
        }
        // A module, or nothing but a few words about itself.
        if ["-m", "--version", "--help"].contains(&word.as_str()) || word.starts_with("--test") {
            return Inner::None;
        }
        if is_short(word, values) && word.len() == 2 {
            words.next();
        } else if is_input(word) || (*name == "deno" && word == "eval") {
            return Inner::Unsure;
        } else if !word.starts_with('-') && !word.contains('=') {
            return Inner::None;
        }
    }
    // It reads its code from its input.
    if sure && !passes_on {
        Inner::Unsure
    } else {
        Inner::None
    }
}

/// `-c`, or one of these letters among others behind one dash, as in `-lc`.
fn is_short(word: &str, letters: &str) -> bool {
    let Some(short) = word.strip_prefix('-').filter(|w| !w.starts_with('-')) else {
        return false;
    };
    // `-W` and `-X` of Python hold a word of their own.
    !short.starts_with(['W', 'X']) && short.contains(|c| letters.contains(c))
        || (short.len() == 1 && letters.contains(short))
}

/// Not a file with code, but what comes in.
fn is_input(word: &str) -> bool {
    word == "-" || ["/dev/", "/proc/"].iter().any(|dir| word.starts_with(dir))
}

/// `npm` for `C:\tools\npm.cmd`.
pub(super) fn program_of(word: &str) -> String {
    let name = word
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(word)
        .to_lowercase();
    let ends = [".exe", ".cmd", ".bat", ".com", ".ps1"];
    let short = ends.iter().find_map(|end| name.strip_suffix(end));
    short.unwrap_or(&name).to_string()
}

/// Whether this is a build, a test, a lint or an install, whose files are those of the project. The
/// rules about files let these run, unless one of their words names such a file.
///
/// `cargo run`, `npm run x` and `make` run what the project says, as its tests do.
pub(super) fn is_known(root: &Path, dir: &Path, words: &[String]) -> bool {
    const ANY: &str = "";
    const PACKAGES: &str = "ci install i add update run run-script test t rebuild build lint";
    const TOOLS: [(&str, &str); 29] = [
        ("npm", PACKAGES),
        ("pnpm", PACKAGES),
        ("yarn", PACKAGES),
        ("bun", PACKAGES),
        (
            "cargo",
            "build b test t check c clippy fmt doc run r bench nextest install fetch update",
        ),
        ("make", ANY),
        ("gmake", ANY),
        ("cmake", ANY),
        ("ctest", ANY),
        ("ninja", ANY),
        ("meson", ANY),
        ("bazel", "build test run"),
        ("go", "build test vet fmt generate install mod run"),
        ("mvn", ANY),
        ("mvnw", ANY),
        ("gradle", ANY),
        ("gradlew", ANY),
        ("dotnet", "build test restore format run"),
        ("docker", "build buildx compose"),
        ("pip", "install"),
        ("uv", "sync lock pip build"),
        ("poetry", "install lock build check"),
        ("bundle", "install"),
        ("composer", "install"),
        ("mix", "test compile format deps.get"),
        ("swift", "build test"),
        ("sbt", ANY),
        ("tox", ANY),
        ("nox", ANY),
    ];
    let name = program_of(&words[0]);
    // The program behind it decides.
    let behind = match (name.as_str(), words.get(1).map(String::as_str)) {
        ("npx" | "bunx", _) => 1,
        ("npm" | "pnpm" | "yarn" | "bun", Some("exec" | "x" | "dlx")) => 2,
        ("uv" | "poetry", Some("run")) => 2,
        _ => 0,
    };
    // `timeout -k 5 600 npm test`. A value that is no number is a doubt.
    if ["timeout", "nice", "nohup", "time", "stdbuf"].contains(&name.as_str()) {
        let own = |w: &&String| w.starts_with('-') || w.starts_with(|c: char| c.is_ascii_digit());
        let at = 1 + words[1..].iter().take_while(own).count();
        return at < words.len() && is_known(root, dir, &words[at..]);
    }
    if behind > 0 && words.len() > behind {
        return is_known(root, dir, &words[behind..]);
    }
    let known = |verbs: &str| {
        // `pnpm -r test` and `npm --prefix web ci`.
        verbs == ANY
            || words[1..]
                .iter()
                .take(4)
                .any(|w| verbs.split(' ').any(|verb| verb == w))
    };
    let docker =
        |words: &[String]| words[1] == "build" || words.get(2).is_some_and(|w| w == "build");
    typed::known(root, dir, words).is_some()
        || TOOLS
            .iter()
            .any(|(tool, verbs)| *tool == name && known(verbs))
            && (name != "docker" || docker(words))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(text: &str) -> Vec<String> {
        text.split('|').map(String::from).collect()
    }

    #[test]
    fn looks_through_what_is_certain() {
        for (text, inside) in [
            ("timeout|60|npm|test", "npm test"),
            ("/usr/bin/env|CI=1|/x/npm.cmd|test", "npm test"),
            ("bash|-lc|npm test", "npm test"),
            ("timeout|9|sh|-c|npm 'test'", "npm test"),
            ("cmd|/d|/c|npm|test", "npm test"),
            ("cmd|/cnpm|test", "npm test"),
            ("powershell|-NoProfile|-Command|npm|test", "npm test"),
            ("docker|compose|exec|app|npm|test", "npm test"),
            ("concurrently|npm test|x", "npm test"),
        ] {
            let look = look(&words(text));
            assert!(
                look.inside.contains(&inside.to_string()),
                "{text}: {look:?}"
            );
            assert!(!look.unsure, "{text}");
        }
        assert_eq!(look(&words("C:\\x\\npm.CMD|test")).whole[1], "npm test");
    }

    #[test]
    fn everything_else_is_a_doubt() {
        for text in [
            "bash",
            "bash|-s",
            "bash|-",
            "sh|/dev/stdin",
            "bash|-c|a; b",
            "bash|-c|$X",
            "bash|-c|-e|a",
            "bash|-o|pipefail|-c|a",
            "bash|--rcfile|x|-c|a",
            "bash|-ceo|pipefail|a b",
            "fish|-C|a|b",
            "cmd",
            "cmd|/c|a^b",
            "cmd|/c|a&b",
            "cmd|/c|%X%",
            "powershell|npm",
            "powershell|-enc|xx",
            "pwsh|-c|a; b",
            "python|-c|x",
            "python3.12|-Ic|x",
            "python",
            "python|-",
            "node|-e|x",
            "node|-r|x|-pe|y",
            "node|--eval=x",
            "perl|-ne|x",
            "deno|eval|x",
            "xargs|npm",
            "su|x",
            "env|-S|a b",
            "env|-u|X|-iS|a",
            "env|bash",
            "sudo|python",
            "npx|-c|a; b",
            "npx|-p|x|-c|a",
            "docker|run|x|sh|-c|a; b",
            "timeout|5|xargs|a",
        ] {
            assert!(look(&words(text)).unsure, "{text}");
        }
        for text in [
            "npm|test",
            "bash|x.sh",
            "bash|-e|x.sh|-c",
            "python|-m|pytest|-c|x",
            "python|x.py|-c|y",
            "python|-W|error|-m|pytest",
            "python|-Werror|x.py",
            "node|x.js|-e",
            "node|--test",
            "pytest|-k|a and (b or c)",
            "npx|eslint|-c|x.json",
            "cargo|test|python",
            "eslint|node",
            "grep|-r|sh|-n",
            "timeout|60|pytest|-k|a (b)",
            "pytest|bash",
            "git|commit|-m|a; b",
            "powershell|-File|x.ps1",
            "python|--version",
            "env|A=b c|npm|test",
        ] {
            assert!(!look(&words(text)).unsure, "{text}");
        }
    }

    #[test]
    fn knows_builds_tests_lints_and_installs() {
        let dir = tempfile::tempdir().unwrap();
        let known = |text: &str| is_known(dir.path(), dir.path(), &words(text));
        for text in [
            "npm|ci",
            "npm|run|x",
            "pnpm|-r|test",
            "npm|--prefix|web|install",
            "make",
            "make|all",
            "cmake|--build|build",
            "docker|build|.",
            "docker|compose|build",
            "docker|buildx|build|.",
            "cargo|run",
            "cargo|doc",
            "cargo|fmt",
            "cargo|test|-p|preci|--|my_test",
            "npx|tsc|--noEmit",
            "uv|run|pytest",
            "eslint|src",
            "pnpm|exec|eslint|src",
            "timeout|600|npm|test",
            "timeout|-k|5|600s|npm|test",
            "nice|-n|5|cargo|build",
            "nohup|make",
        ] {
            assert!(known(text), "{text}");
        }
        for text in [
            "cat|x",
            "npm|publish",
            "cargo|publish",
            "docker|run|x",
            "docker|compose|up",
            "npx|cat|x",
            "uv|run|cat|x",
            "tool",
            "bash|-c|npm test",
            "git|status",
            "docker",
            "timeout|600|cat|x",
            "timeout|600",
        ] {
            assert!(!known(text), "{text}");
        }
    }
}
