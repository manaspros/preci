//! What a command line starts with `preci -- <command>`, for the permission rules of an agent, which
//! don't look behind `preci --`.
//!
//! No list of spellings is ever complete: a shell can put a command together from pieces. So this
//! doesn't try to find every one. It counts the places where the text has `preci`, and each has to
//! be explained by a command that was read to its end. If one is left over, the look is
//! [`Look::unsure`], and the caller must ask.

use crate::typed::Syntax;
use crate::{powershell, shell, verdict};

#[derive(Debug, Default)]
pub struct Look {
    /// It may have too many, but only when it is `unsure`.
    pub calls: Vec<Behind>,
    /// preci could start something here that is not in `calls`, or not whole.
    pub unsure: bool,
    /// The text has `preci` itself. Otherwise there is only a variable in front of a `--`.
    pub named: bool,
}

/// A command that preci is to start.
#[derive(Debug, PartialEq, Eq)]
pub struct Behind {
    /// As it would be typed without preci.
    pub text: String,
    /// What a permission rule can be about: this command, and the ones inside of it, in the ways
    /// they can be written.
    pub forms: Vec<String>,
    /// The words, if none of them is only known to the shell.
    pub words: Option<Vec<String>>,
}

#[derive(Debug, Default)]
pub(crate) struct Word {
    pub text: String,
    /// Nothing in it is put in by the shell later, such as a variable.
    pub fixed: bool,
}

/// One command as its words, without files after `<` and `>`.
#[derive(Debug, Default)]
pub(crate) struct Line {
    pub words: Vec<Word>,
    /// It goes on with the result of what is in the brackets after it.
    pub opened: bool,
    /// It is the last one in brackets, and its result may be a part of another command.
    pub closed: bool,
}

/// These run a command that is in their arguments.
const CARRIERS: &str = "\
    sh bash zsh dash ash ksh fish cmd powershell pwsh eval iex invoke-expression env nohup nice time \
    timeout stdbuf xargs command exec builtin sudo doas winpty setsid busybox script start";

/// They only pass text on, also when it looks like a command.
const TEXT_ONLY: &str = "\
    echo printf cd true ls cat head tail grep wc write-host write-output set-location";

const DEEPEST: usize = 4;

pub fn look(text: &str, syntax: Syntax) -> Look {
    let named = mentions(text) > 0;
    let mut look = Look {
        named,
        ..Look::default()
    };
    // `$x -- npm test`: what is in a variable can be preci as well.
    let variable = text.contains('$') && (named || has_dashes(text));
    let direct = named && (has_dashes(text) || goes_on_unclear(text));
    // Most commands end here.
    if !direct && !variable {
        return look;
    }
    let read = read(text, syntax, 0, &mut look.calls);
    let clear = read.all_explained && !read.program_unclear;
    if !clear {
        loosely(text, syntax, &mut look.calls);
        look.unsure = named && (direct || (!read.all_explained && read.program_unclear));
    }
    look
}

struct Read {
    /// Every `preci` in the text is in a command that is known whole.
    all_explained: bool,
    /// A program has its name from a variable or another command.
    program_unclear: bool,
}

fn read(text: &str, syntax: Syntax, depth: usize, calls: &mut Vec<Behind>) -> Read {
    let lines = match syntax {
        Syntax::Posix => posix(text),
        Syntax::PowerShell => powershell::lines(text),
    };
    let Some(lines) = lines.filter(|_| depth < DEEPEST) else {
        return Read {
            all_explained: false,
            program_unclear: false,
        };
    };
    let nothing_runs_text = lines.iter().all(|line| only_text(&line.words));
    let mut explained = 0;
    for line in &lines {
        explained += explain(line, nothing_runs_text, depth, calls);
    }
    Read {
        all_explained: explained >= mentions(text),
        program_unclear: lines.iter().any(program_unclear),
    }
}

fn posix(text: &str) -> Option<Vec<Line>> {
    let commands = shell::commands(text)?;
    let commands = commands.into_iter().filter(|c| c.scope == 0);
    let word = |text: String| Word {
        fixed: !text.contains('$') && !has_braces(&text) && !has_cmd_variable(&text),
        text,
    };
    Some(
        commands
            .map(|c| Line {
                words: c.words.into_iter().map(word).collect(),
                ..Line::default()
            })
            .collect(),
    )
}

/// `{a,b}` and `{1..3}`, which become several words.
fn has_braces(word: &str) -> bool {
    word.split('{')
        .skip(1)
        .any(|rest| rest.contains(',') || rest.contains(".."))
}

/// `%NAME%`.
fn has_cmd_variable(word: &str) -> bool {
    word.split('%').skip(1).count() > 1
        && word
            .split('%')
            .skip(1)
            .any(|name| name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_'))
}

fn program_unclear(line: &Line) -> bool {
    let words = &line.words;
    let start = match words.get(1) {
        // `$x = command` in PowerShell.
        Some(w) if ["=", "+="].contains(&w.text.as_str()) => 2,
        _ => words.iter().take_while(|w| is_assignment(&w.text)).count(),
    };
    let Some(first) = words.get(start) else {
        return false;
    };
    // `& ($x) -- npm test`, and not `if ($x) { ... }`.
    let condition = line.closed && words.len() == start + 1;
    is_dashes(first) || (!first.fixed && !condition && !words.get(start + 1).is_some_and(is_dashes))
}

/// Takes the commands behind `preci --` in `line`, and says how many `preci` in it are explained.
fn explain(line: &Line, nothing_runs_text: bool, depth: usize, calls: &mut Vec<Behind>) -> usize {
    let words = &line.words;
    let is_git = words.first().is_some_and(|w| w.text == "git");
    if only_text(words) {
        // The text of `echo` can go to a shell, the one of `git commit` doesn't.
        let clear = is_git || nothing_runs_text;
        let all = words.iter().map(|w| mentions(&w.text)).sum();
        return if clear { all } else { 0 };
    }
    let carrier = words.iter().find(|w| listed_program(&w.text));
    let mut explained = 0;
    for (i, word) in words.iter().enumerate() {
        let after = &words[i + 1..];
        let mentions = mentions(&word.text);
        let clear = if program_of(&word.text) == "preci" {
            let assigned = i > 0 && ["=", "+="].contains(&words[i - 1].text.as_str());
            preci_is_clear(line, after, carrier.is_some() || assigned, calls)
        } else if word.text.contains(char::is_whitespace) {
            let inside = mentions > 0 || (word.text.contains('$') && has_dashes(&word.text));
            carrier.filter(|_| inside).is_some_and(|carrier| {
                let read = read(&word.text, inner_syntax(carrier), depth + 1, calls);
                read.all_explained && !read.program_unclear
            })
        } else {
            if word.text.contains('$') && after.first().is_some_and(is_dashes) {
                take(&after[1..], line.opened, calls);
            }
            word.fixed && !is_assignment(&word.text)
        };
        if clear {
            explained += mentions;
        }
    }
    explained
}

/// Whether it is known what this `preci` does with the words after it.
fn preci_is_clear(line: &Line, after: &[Word], passed_on: bool, calls: &mut Vec<Behind>) -> bool {
    let all_fixed = !line.opened && after.iter().all(|w| w.fixed);
    if let Some(dashes) = after.iter().position(is_dashes) {
        let rest = &after[dashes + 1..];
        take(rest, line.opened, calls);
        let pattern = |w: &Word| w.text.contains(['*', '?', '[']);
        // With nothing behind it, the command may be somewhere this didn't look.
        return all_fixed && rest.first().is_some_and(|w| !pattern(w));
    }
    match after.first() {
        // Whoever starts it can add more.
        None => !passed_on && !line.opened && !line.closed,
        // `preci run` and the like never start another command.
        Some(word) if word.fixed && !word.text.starts_with('-') => true,
        Some(_) => all_fixed,
    }
}

fn take(rest: &[Word], opened: bool, calls: &mut Vec<Behind>) {
    // An option is no program: `cargo test -p preci -- --nocapture`.
    if rest.first().is_none_or(|w| w.text.starts_with('-')) {
        return;
    }
    let words: Vec<String> = rest.iter().map(|w| w.text.clone()).collect();
    calls.push(Behind {
        text: words.join(" "),
        forms: forms_of(&words),
        words: (!opened && rest.iter().all(|w| w.fixed)).then_some(words),
    });
}

/// Word by word, for a text that can't be read. It may find too many.
fn loosely(text: &str, syntax: Syntax, calls: &mut Vec<Behind>) {
    let texts = match syntax {
        // `\` is a part of a path, or it hides the letter after it.
        Syntax::Posix => ["/", ""].map(|to| text.replace("\\\n", "").replace('\\', to)),
        Syntax::PowerShell => {
            let text = text.replace("`\r\n", " ").replace("`\n", " ");
            let space = |c: char| {
                if c.is_whitespace() && c != '\n' {
                    ' '
                } else {
                    c
                }
            };
            let text: String = text.replace(['`', '^'], "").chars().map(space).collect();
            [text, String::new()]
        }
    };
    for text in texts {
        let words = loose_words(&text);
        for part in words.split(|w| w == "\n") {
            for (i, pair) in part.windows(2).enumerate() {
                if pair[1] == "--" && (program_of(&pair[0]) == "preci" || pair[0].contains('$')) {
                    let rest = &part[i + 2..];
                    if !rest.is_empty() {
                        calls.push(Behind {
                            text: rest.join(" "),
                            forms: forms_of(rest),
                            words: None,
                        });
                    }
                }
            }
        }
    }
}

fn forms_of(words: &[String]) -> Vec<String> {
    let mut forms = Vec::new();
    // cmd takes `^` out.
    let bare: Vec<String> = words.iter().map(|w| w.replace('^', "")).collect();
    for words in [words, &bare] {
        let flat = words.iter().flat_map(|w| loose_words(w));
        let flat: Vec<String> = flat.filter(|w| w != "\n").collect();
        let Some(first) = flat.first() else { continue };
        let inside = listed_program(first) || first.contains('=') || program_of(first) == "preci";
        let starts = if inside { flat.len() } else { 1 };
        forms.push(format!("preci -- {}", flat.join(" ")));
        for start in 0..starts {
            let mut command = flat[start..].to_vec();
            forms.push(command.join(" "));
            command[0] = program_of(&command[0]);
            forms.push(command.join(" "));
        }
    }
    forms.sort();
    forms.dedup();
    forms
}

fn only_text(words: &[Word]) -> bool {
    const GIT: [&str; 8] = [
        "add", "commit", "diff", "log", "push", "show", "status", "tag",
    ];
    const GH: [&str; 3] = ["issue", "pr", "release"];
    let word = |i: usize| words.get(i).map_or("", |w| w.text.as_str());
    match word(0) {
        "git" => GIT.contains(&word(1)),
        "gh" => GH.contains(&word(1)),
        first => verdict::listed(TEXT_ONLY, &first.to_lowercase()),
    }
}

fn is_assignment(word: &str) -> bool {
    word.split_once('=').is_some_and(|(name, _)| {
        !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    })
}

fn is_dashes(word: &Word) -> bool {
    word.text.replace('^', "") == "--"
}

fn inner_syntax(carrier: &Word) -> Syntax {
    match program_of(&carrier.text).as_str() {
        "powershell" | "pwsh" | "iex" | "invoke-expression" => Syntax::PowerShell,
        _ => Syntax::Posix,
    }
}

fn listed_program(word: &str) -> bool {
    verdict::listed(CARRIERS, &program_of(word))
}

/// `npm` for `C:\tools\npm.cmd`.
fn program_of(word: &str) -> String {
    let name = word.rsplit(['/', '\\']).next().unwrap_or(word);
    let name = name.replace('^', "").to_lowercase();
    let short = ENDS.iter().find_map(|end| name.strip_suffix(end));
    short.unwrap_or(&name).trim_end_matches('.').to_string()
}

const ENDS: [&str; 5] = [".exe", ".cmd", ".bat", ".com", ".ps1"];

/// Words without their quotes, and a line break between commands.
fn loose_words(text: &str) -> Vec<String> {
    let text: String = text
        .chars()
        .filter(|c| !QUOTES.contains(c))
        .flat_map(|c| match c {
            ';' | '|' | '&' | '(' | ')' | '{' | '}' | '\n' | '`' => vec![' ', '\n', ' '],
            c => vec![c],
        })
        .collect();
    let words = text.split([' ', '\t', '\r']).filter(|w| !w.is_empty());
    words.map(String::from).collect()
}

// ---- the text as it is, before any shell has read it ----

const QUOTES: [char; 10] = [
    '\'', '"', '\u{2018}', '\u{2019}', '\u{201a}', '\u{201b}', '\u{201c}', '\u{201d}', '\u{201e}',
    '\u{201f}',
];

/// The place after `at` and everything that some shell takes out of a word.
fn past_hidden(chars: &[char], mut at: usize) -> usize {
    while let Some(c) = chars.get(at) {
        let joined = ['\n', '\r'].contains(c) && at > 0 && ['\\', '\r'].contains(&chars[at - 1]);
        if !(joined || QUOTES.contains(c) || ['\\', '`', '^'].contains(c)) {
            break;
        }
        at += 1;
    }
    at
}

fn in_a_name(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '-'
}

/// How often `text` has `preci` as the name of a program, in whatever way it is quoted.
fn mentions(text: &str) -> usize {
    ends_of_mentions(&text.chars().collect::<Vec<_>>()).len()
}

fn ends_of_mentions(chars: &[char]) -> Vec<usize> {
    let is_one = |start: usize| {
        if start > 0 && (in_a_name(chars[start - 1]) || chars[start - 1] == '.') {
            return None;
        }
        let mut at = start;
        for (i, wanted) in "preci".chars().enumerate() {
            if i > 0 {
                at = past_hidden(chars, at);
            }
            if chars.get(at)?.to_ascii_lowercase() != wanted {
                return None;
            }
            at += 1;
        }
        let next = past_hidden(chars, at);
        let ends = match chars.get(next) {
            Some('.') => {
                let end = chars[next + 1..].iter().take_while(|c| in_a_name(**c));
                let end: String = end.map(char::to_ascii_lowercase).collect();
                ENDS.contains(&format!(".{end}").as_str())
            }
            Some('/') => false,
            Some(c) => !in_a_name(*c),
            None => true,
        };
        ends.then_some(at)
    };
    (0..chars.len()).filter_map(is_one).collect()
}

/// Whether `--` stands alone somewhere, in whatever way it is quoted.
fn has_dashes(text: &str) -> bool {
    let chars: Vec<char> = text.chars().collect();
    (0..chars.len()).any(|start| {
        let second = past_hidden(&chars, start + 1);
        chars[start] == '-'
            && (start == 0 || !in_a_name(chars[start - 1]))
            && chars.get(second) == Some(&'-')
            && !chars
                .get(past_hidden(&chars, second + 1))
                .is_some_and(|c| in_a_name(*c))
    })
}

/// Whether a word that only the shell knows follows a `preci`: it can be `--`.
fn goes_on_unclear(text: &str) -> bool {
    let chars: Vec<char> = text.chars().collect();
    ends_of_mentions(&chars).into_iter().any(|end| {
        for word in chars[end..].split(|c| c.is_whitespace()) {
            if word.iter().any(|c| "$`{@*?(".contains(*c)) {
                return true;
            }
            let mut seen = word
                .iter()
                .filter(|c| !QUOTES.contains(c) && !['\\', '^'].contains(c));
            if seen.next().is_some_and(|c| *c != '-') {
                return false;
            }
        }
        false
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(text: &str, syntax: Syntax) -> (Vec<String>, bool) {
        let look = look(text, syntax);
        let mut texts: Vec<String> = look.calls.into_iter().map(|c| c.text).collect();
        // In doubt it is read in more than one way.
        texts.dedup();
        (texts, look.unsure)
    }

    #[test]
    fn finds_what_preci_is_to_start() {
        for (text, calls) in [
            ("preci -- npm test", &["npm test"][..]),
            ("a && 'x y/preci.exe' '--' npm 't' | b", &["npm t"]),
            ("bash -c \"cd x; preci -- a\" && preci -- b", &["a", "b"]),
            ("preci run", &[]),
            ("git log -- preci", &[]),
            ("git commit -m 'preci -- x'", &[]),
            ("preci run $X -- y", &["y"]),
        ] {
            let found = texts(text, Syntax::Posix);
            assert_eq!(
                found,
                (
                    calls.iter().map(|c| c.to_string()).collect(),
                    text.contains('$')
                ),
                "{text}"
            );
        }
        let forms = &look("preci -- CI=1 /bin/npm.cmd test", Syntax::Posix).calls[0].forms;
        assert!(forms.contains(&"npm test".to_string()), "{forms:?}");
    }

    #[test]
    fn counts_the_name_of_the_program_only() {
        for (text, count) in [
            ("preci 'C:\\a b\\preci.exe' ./preci; \"pre\"ci", 4),
            ("pre\\\nci p`reci PRECI", 3),
            ("preci-cli .preci.yml preci/src preci.md xpreci", 0),
        ] {
            assert_eq!(mentions(text), count, "{text}");
        }
        for text in ["a -- b", "{a,--,b}", "a -\"-\" b", "a --", "a ^-^- b"] {
            assert!(has_dashes(text), "{text}");
        }
        for text in ["a --b", "a ---", "a-- b", "a - - b"] {
            assert!(!has_dashes(text), "{text}");
        }
    }

    /// Whatever the text is, it is read without a panic, which would be no answer. And a plain call
    /// in front of it is never overlooked.
    #[test]
    fn no_text_is_too_odd() {
        const PIECES: [&str; 32] = [
            "preci", " ", "--", " -- ", "npm test", "'", "\"", "`", "\\", "\n", "\r\n", "$", "$(",
            "(", ")", "{", "}", "@", "@'\n", "\n'@", "<#", "#>", "#", ">", "<<<", "|", "&", "^",
            "--%", ",", "\u{2019}", "bash -c ",
        ];
        let mut seed = 7_u64;
        for _ in 0..20_000 {
            let mut text = String::new();
            for _ in 0..8 {
                seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
                text.push_str(PIECES[(seed >> 59) as usize]);
            }
            for syntax in [Syntax::Posix, Syntax::PowerShell] {
                look(&text, syntax);
                let found = look(&format!("preci -- npm test; {text}"), syntax);
                let has = |c: &Behind| c.forms.iter().any(|f| f.starts_with("npm test"));
                assert!(found.unsure || found.calls.iter().any(has), "{text:?}");
            }
        }
    }
}
