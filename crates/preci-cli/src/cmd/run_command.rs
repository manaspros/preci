//! `preci -- <command>`: any one command, protected like a check.
//! It is no run of the checks: nothing of it is in the index, the pass cache or a signoff.
//!
//! stdout belongs to the command. What preci has to say goes to stderr, and only when there is
//! something to say.

use std::path::{Path, PathBuf};

use preci_core::git::Repo;
use preci_core::report::Shortage;
use preci_core::starter::Starter;
use preci_discover::typed;
use preci_runner::Governed;
use preci_runner::command::{Command, Ending, Ends, Tries, run};

use super::{refused, rules};

/// `preci run` never takes a command. Whoever allowed it allowed the checks of the repo.
pub(super) fn not_with_run(words: &[String]) -> i32 {
    let how = to_paste(words)
        .unwrap_or_else(|| format!("type `preci --` and then the command by hand. {NOT_SAFE}"));
    say(&format!(
        "`preci run` only runs the checks and takes no command. To run one of your own: {how}"
    ));
    1
}

const NOT_SAFE: &str =
    "preci prints no line to paste, because the shell could read something in it as something else";

/// How to start `words` once more.
fn again(words: &[String]) -> String {
    to_paste(words).unwrap_or_else(|| format!("type the same command by hand. {NOT_SAFE}"))
}

/// The line to be pasted into the shell that started this preci. `None` when none is safe there.
fn to_paste(words: &[String]) -> Option<String> {
    Some(format!("preci -- {}", as_typed(words)?))
}

/// The same without preci.
fn as_typed(words: &[String]) -> Option<String> {
    let shell = Paste::into(Starter::find().shell().as_deref());
    let safe = words.iter().all(|word| is_safe(word, shell));
    safe.then(|| line_of(words, shell))
}

fn is_safe(word: &str, shell: Paste) -> bool {
    match shell {
        Paste::Posix => true,
        // Inside of quotes it still puts in `%NAME%`, and `"` ends them, also behind a `\`.
        Paste::Cmd => !word.contains(['"', '%', '\n', '\r']),
        // It drops `--%` in any quotes. How it passes the others on depends on the program behind it.
        Paste::PowerShell { .. } => {
            word != "--%"
                && !word.contains("\\\"")
                && !word.contains(|c: char| c.is_whitespace() && c != ' ')
        }
    }
}

pub(super) fn run_command(words: Vec<String>) -> i32 {
    let dir = match std::env::current_dir() {
        Ok(dir) => dir,
        Err(e) => {
            say(&format!(
                "the folder you are in can't be read ({e}). Go to another one, then run: {}",
                again(&words)
            ));
            return 1;
        }
    };
    if let Some(rules::Against { why, replaced }) = rules::against(&words, &dir) {
        refused::note(&words);
        const KEEP: &str = "with all that stood in front of `preci --`";
        let how = match as_typed(&words) {
            _ if replaced => {
                "Run it again without `preci --`, as you typed it: the rule is about something that the shell replaces".into()
            }
            Some(line) => format!("Run it without preci, {KEEP}: {line}"),
            None => format!("Type the same command by hand without preci, {KEEP}. {NOT_SAFE}"),
        };
        say(&format!("nothing was started, because {why}. {how}"));
        return 2;
    }
    // Whatever is wrong with the repo, the command can run.
    let repo = super::open_repo().ok().flatten();
    let root = repo.as_ref().and_then(|r| root_above(&dir, &r.root));
    let root = root.unwrap_or_else(|| dir.clone());
    let kind = typed::known(&root, &dir, &words);
    let typed = words.clone();
    let command = Command {
        name: name_of(&words),
        repeatable: typed::may_repeat(&root, &dir, &words),
        ends: match kind {
            Some(_) => Ends::Yes,
            None if typed::is_endless(&root, &dir, &words) => Ends::No,
            None => Ends::Unsure,
        },
        def: typed::definition(words, &dir, kind),
        root,
    };
    let by = governed(repo.as_ref(), &command.root, &dir);
    let tell = |line: String| say(&format!("{line}."));
    match super::runtime().block_on(run(&command, &by, tell)) {
        Ending::Exited { code, hint } => {
            if let Some(hint) = hint {
                say(&format!(
                    "{hint}. If the error above is about memory, run it again: {}",
                    again(&typed)
                ));
            }
            code
        }
        Ending::NotStarted { code, why } => {
            say(&format!("{why}. Correct that, then run: {}", again(&typed)));
            code
        }
        Ending::Lost { why } => {
            say(&format!("{why}. Run it again: {}", again(&typed)));
            3
        }
        Ending::NoMemory { shortage, tries } => {
            for line in no_memory(&command.name, &shortage, tries, &again(&typed)) {
                say(&line);
            }
            3
        }
        Ending::Abandoned { ran } => {
            let what = if ran { "was stopped" } else { "did not start" };
            say(&format!(
                "`{}` {what}, because the shell or the agent that started it has ended. There is no result. With `nohup` in front it goes on without them. Run it again: {}",
                command.name,
                again(&typed)
            ));
            3
        }
    }
}

/// On stderr. Whoever started preci may have closed it, which must not end preci in a panic.
fn say(line: &str) {
    use std::io::Write;
    let _ = writeln!(std::io::stderr(), "preci: {line}");
}

/// Three lines: what happened, what used the memory, and what to do.
fn no_memory(name: &str, shortage: &Shortage, tries: Tries, again: &str) -> [String; 3] {
    let what = match (tries, shortage.computer) {
        (Tries::None, _) => format!("`{name}` did not start. This is not a failure of the code"),
        (_, true) => format!("`{name}` has no result. This is not a failure of the code"),
        // It says so in `why`: far more than before.
        (_, false) => format!("`{name}` has no result"),
    };
    let most = match shortage.running.as_slice() {
        [] => String::new(),
        all if tries == Tries::None => format!(" It waited for {}.", all.join(", ")),
        all => format!(" Most of the memory was used by {}.", all.join(", ")),
    };
    let then = match tries {
        Tries::None | Tries::Two => "Free some memory, then run",
        Tries::OnlyOne => {
            "It was not run again, because it may have changed something. Look at that and free some memory, then run"
        }
        Tries::InputIsRead => {
            "It was not run again, because it may have read its input. Free some memory, then run it with the same input"
        }
        Tries::OutputHasBegun => {
            "It was not run again, because a part of its output may be written. Free some memory, then run"
        }
    };
    [
        format!("not enough memory: {what}."),
        format!("{}.{most}", upper_first(&shortage.why)),
        format!("{then}: {again}"),
    ]
}

fn upper_first(text: &str) -> String {
    let mut chars = text.chars();
    // `preci` stays as it is.
    match chars.next() {
        Some(first) if !text.starts_with("preci") => first.to_uppercase().chain(chars).collect(),
        _ => text.to_string(),
    }
}

/// `dir` is below `root`, in whatever way the two are written: the root in the form of `dir`.
fn root_above(dir: &Path, root: &Path) -> Option<PathBuf> {
    if dir.starts_with(root) {
        return Some(root.to_path_buf());
    }
    let root = root.canonicalize().ok()?;
    let same = |d: &&Path| d.canonicalize().is_ok_and(|d| d == root);
    dir.ancestors().find(same).map(Path::to_path_buf)
}

fn governed(repo: Option<&Repo>, root: &Path, dir: &Path) -> Governed {
    let mut by = match repo {
        Some(repo) => crate::machine::governed(repo, "command"),
        None => crate::machine::governed_in(dir, "command"),
    };
    // The same words in another folder are another command.
    if let Ok(below) = dir.strip_prefix(root) {
        by.scope.push_str(&format!("|{}", below.display()));
    }
    by
}

/// `cargo test` for all of its options. Others see it, so it must not hold more: an argument can be
/// a password.
fn name_of(words: &[String]) -> String {
    let program = words[0].rsplit(['/', '\\']).next().unwrap_or(&words[0]);
    let plain =
        |w: &&String| w.len() < 30 && w.chars().all(|c| c.is_ascii_alphabetic() || c == ':');
    match words.get(1).filter(plain) {
        Some(word) => format!("{program} {word}"),
        None => program.to_string(),
    }
}

/// The shell that a line is pasted into.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Paste {
    Posix,
    /// The one that comes with Windows, which takes `"` out of an argument, and the newer `pwsh`.
    PowerShell {
        old: bool,
    },
    Cmd,
}

impl Paste {
    fn into(shell: Option<&str>) -> Paste {
        match shell {
            Some("powershell") => Paste::PowerShell { old: true },
            Some("pwsh") => Paste::PowerShell { old: false },
            Some("cmd") => Paste::Cmd,
            None if cfg!(windows) => Paste::PowerShell { old: true },
            _ => Paste::Posix,
        }
    }
}

/// The words as they can be typed again.
fn line_of(words: &[String], shell: Paste) -> String {
    let words: Vec<String> = words.iter().map(|w| quoted(w, shell)).collect();
    words.join(" ")
}

fn quoted(word: &str, shell: Paste) -> String {
    // PowerShell cuts `-a.b` and `-a:b` in two.
    let option = matches!(shell, Paste::PowerShell { .. }) && word.starts_with('-');
    let safe = |c: char| {
        c.is_ascii_alphanumeric()
            || "-_/=+".contains(c)
            || (".:".contains(c) && !option)
            || (c == '\\' && shell == Paste::Cmd)
    };
    if !word.is_empty() && word.chars().all(safe) {
        return word.to_string();
    }
    match shell {
        Paste::Posix => format!("'{}'", word.replace('\'', "'\\''")),
        Paste::PowerShell { old: false } => format!("'{}'", doubled(word)),
        Paste::PowerShell { old: true } if word.is_empty() => "'\"\"'".into(),
        Paste::PowerShell { old: true } => {
            let mut word = doubled(&word.replace('"', "\\\""));
            if word.ends_with('\\') && word.contains(' ') {
                word.push('\\');
            }
            format!("'{word}'")
        }
        Paste::Cmd if word.ends_with('\\') => format!("\"{word}\\\""),
        Paste::Cmd => format!("\"{}\"", word.replace('"', "\\\"")),
    }
}

/// PowerShell ends a string at each of these, and takes two of them for one.
fn doubled(word: &str) -> String {
    let single = |c| "'\u{2018}\u{2019}\u{201a}\u{201b}".contains(c);
    let twice = word.chars().flat_map(|c| [Some(c), single(c).then_some(c)]);
    twice.flatten().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_has_no_secrets_and_a_line_can_be_typed() {
        let words = |list: &[&str]| list.iter().map(|w| (*w).to_string()).collect::<Vec<_>>();
        assert_eq!(
            name_of(&words(&["/usr/bin/cargo", "test", "x"])),
            "cargo test"
        );
        assert_eq!(name_of(&words(&["tool", "--token=abc"])), "tool");
        assert_eq!(name_of(&words(&["tool"])), "tool");
        assert_eq!(
            line_of(
                &words(&["pytest", "-k", "a or b", "", "src/x.py"]),
                Paste::Posix
            ),
            "pytest -k 'a or b' '' src/x.py"
        );
    }

    #[test]
    fn no_line_for_what_a_shell_reads_in_its_own_way() {
        const OLD: Paste = Paste::PowerShell { old: true };
        for word in ["a\\\"b", "a\u{a0}b\\", "a\tb", "a\nb", "--%"] {
            assert!(!is_safe(word, OLD), "{word:?}");
            assert!(is_safe(word, Paste::Posix), "{word:?}");
        }
        for word in ["a b\\", "a\"b", "--", "it's", "100%"] {
            assert!(is_safe(word, OLD), "{word:?}");
        }
        assert!(!is_safe("100%", Paste::Cmd));
    }

    #[test]
    fn a_line_is_quoted_for_the_shell_it_goes_to() {
        const NEW: Paste = Paste::PowerShell { old: false };
        const OLD: Paste = Paste::PowerShell { old: true };
        for (word, posix, new, old, cmd) in [
            (
                "it's $(x)",
                r"'it'\''s $(x)'",
                "'it''s $(x)'",
                "'it''s $(x)'",
                "\"it's $(x)\"",
            ),
            (r"C:\a\b", r"'C:\a\b'", r"'C:\a\b'", r"'C:\a\b'", r"C:\a\b"),
            ("a\"b", "'a\"b'", "'a\"b'", "'a\\\"b'", "\"a\\\"b\""),
            (
                "a\u{2019};b",
                "'a\u{2019};b'",
                "'a\u{2019}\u{2019};b'",
                "'a\u{2019}\u{2019};b'",
                "\"a\u{2019};b\"",
            ),
            (r"a b\", r"'a b\'", r"'a b\'", r"'a b\\'", r#""a b\\""#),
            ("-a.b", "-a.b", "'-a.b'", "'-a.b'", "-a.b"),
            ("", "''", "''", "'\"\"'", "\"\""),
            ("--x=1", "--x=1", "--x=1", "--x=1", "--x=1"),
        ] {
            let got = [Paste::Posix, NEW, OLD, Paste::Cmd].map(|shell| quoted(word, shell));
            assert_eq!(got, [posix, new, old, cmd], "{word}");
        }
    }
}
