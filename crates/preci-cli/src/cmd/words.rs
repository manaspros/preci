//! What a permission rule can be about in the words of `preci -- <command>`.
//!
//! These are the real words, after every shell. So nothing is read cleverly here: a command inside
//! of the command is looked at when it is as plain as can be, and any other one is a doubt.

use preci_discover::typed::{self, Syntax};

#[derive(Debug, Default)]
pub(super) struct Look {
    /// The command, in the ways that a rule can name it.
    pub whole: Vec<String>,
    /// What stands further inside, such as `npm test` in `timeout 60 npm test`.
    pub inside: Vec<String>,
    /// Code for an interpreter such as Python. Claude Code doesn't look into it.
    pub code: Vec<String>,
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

/// So do these, but not only: `docker run x npm test`, `find . -exec npm test`.
const CAN_PASS_ON: [&str; 36] = [
    "find",
    "docker",
    "podman",
    "nerdctl",
    "kubectl",
    "uv",
    "uvx",
    "poetry",
    "pipx",
    "pipenv",
    "pdm",
    "hatch",
    "bundle",
    "direnv",
    "devbox",
    "mise",
    "asdf",
    "nix",
    "dotenv",
    "dotenvx",
    "cross-env",
    "concurrently",
    "ssh",
    "ssh-agent",
    "strace",
    "ltrace",
    "gdb",
    "valgrind",
    "perf",
    "hyperfine",
    "xvfb-run",
    "nodemon",
    "watchexec",
    "start",
    "call",
    "eval",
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
    // Behind any other program a word is only a word, as in `cargo test curl`.
    let commands = if passes_on(words) { words.len() } else { 1 };
    for start in 0..commands {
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
    let mut passed_on = true;
    for (at, word) in words[..commands].iter().enumerate() {
        // `npx -c "npm test"`, `concurrently "npm test"`: one word that is a command.
        if at > 0
            && word.contains(char::is_whitespace)
            && let Some(inner) = typed::one_command(word, Syntax::Posix)
        {
            add(&inner, depth + 1, look);
        }
        let name = program_of(word);
        match inner(&name, &words[at + 1..], passed_on) {
            Inner::None => {}
            Inner::Commands(all) => all.iter().for_each(|inner| add(inner, depth + 1, look)),
            Inner::Code => look.code.push(words[at + 1..].join(" ")),
            Inner::Unsure => look.unsure = true,
        }
        passed_on &= PASS_ON.contains(&name.as_str()) || at > 0;
    }
}

fn passes_on(words: &[String]) -> bool {
    let name = program_of(&words[0]);
    let has = |list: &[&str]| list.contains(&name.as_str());
    let runs = |w: &String| ["exec", "dlx", "x"].contains(&w.as_str());
    has(&PASS_ON)
        || has(&CAN_PASS_ON)
        || has(&NEVER_CERTAIN)
        || has(&["npm", "pnpm", "yarn", "bun"]) && words.iter().skip(1).take(3).any(runs)
}

enum Inner {
    None,
    Commands(Vec<Vec<String>>),
    Code,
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

/// The commands in `code`, when each is a plain one. A word of the shell itself is none.
fn plain(code: &str, syntax: Syntax) -> Inner {
    const OF_THE_SHELL: &str = " if then elif else fi while until for select do done case esac function time coproc trap alias ";
    let parts: Vec<&str> = match syntax {
        // A part of a text in quotes has one quote too many, so it is no command.
        Syntax::Posix => code
            .split(['\n', ';', '|'])
            .flat_map(|p| p.split("&&"))
            .collect(),
        Syntax::PowerShell => vec![code],
    };
    let parts = parts.into_iter().filter(|p| !p.trim().is_empty());
    let commands: Option<Vec<_>> = parts
        .map(|part| {
            let words = typed::one_command(part, syntax)?;
            let first = format!(" {} ", words[0]);
            (!OF_THE_SHELL.contains(&first)).then_some(words)
        })
        .collect();
    match commands {
        Some(commands) if !commands.is_empty() => Inner::Commands(commands),
        _ => Inner::Unsure,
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
        true => {
            let words = code.split_whitespace().map(String::from);
            let words: Vec<String> = words.collect();
            if words.is_empty() {
                Inner::Unsure
            } else {
                Inner::Commands(vec![words])
            }
        }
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
        let long =
            LONG.iter().any(|long| word.starts_with(long)) || (*name == "deno" && word == "eval");
        if is_short(word, code) || long {
            return if passes_on {
                Inner::Unsure
            } else {
                Inner::Code
            };
        }
        // A module, or nothing but a few words about itself.
        if ["-m", "--version", "--help"].contains(&word.as_str()) || word.starts_with("--test") {
            return Inner::None;
        }
        if is_short(word, values) && word.len() == 2 {
            words.next();
        } else if is_input(word) {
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
    // `-W` and `-X` of Python hold a word of their own, and so does `-I` of Ruby and Perl.
    let holds_a_word =
        short.starts_with(['W', 'X']) || (short.starts_with('I') && !letters.contains('c'));
    !holds_a_word && short.contains(|c| letters.contains(c))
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
            ("bash|-c|a && b x; npm test\nc", "npm test"),
            ("docker|run|x|sh|-c|a; npm test", "npm test"),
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
            "bash|-c|$X",
            "bash|-c|a; $X",
            "bash|-c|a 'b; c'",
            "bash|-c|if a; then b; fi",
            "bash|-c|",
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
            "python",
            "python|-",
            "xargs|npm",
            "su|x",
            "env|-S|a b",
            "env|-u|X|-iS|a",
            "env|bash",
            "sudo|python",
            "npx|-c|a; b",
            "npx|-p|x|-c|a",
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
            "ruby|-Itest|test/a.rb",
            "bash|-c|a; b",
        ] {
            assert!(!look(&words(text)).unsure, "{text}");
        }
    }

    #[test]
    fn code_is_kept_apart() {
        for text in [
            "python|-c|x",
            "python3.12|-Ic|x",
            "node|-e|x",
            "node|-r|x|-pe|y",
            "node|--eval=x",
            "perl|-ne|x",
            "deno|eval|x",
            "timeout|9|ruby|-e|x",
        ] {
            let look = look(&words(text));
            assert!(!look.unsure && !look.code.is_empty(), "{text}: {look:?}");
        }
        assert!(look(&words("ruby|-Itest|x.rb")).code.is_empty());
        assert!(look(&words("cargo|test|rm")).inside.is_empty());
    }
}
