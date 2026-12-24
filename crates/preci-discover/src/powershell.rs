//! Splits a command line into words as PowerShell does. As [`crate::shell`] it is no shell, and gives
//! up (`None`) on what it might get wrong.

use std::iter::Peekable;
use std::str::Chars;

use crate::behind::{Line, Word};

const SINGLE: [char; 5] = ['\'', '\u{2018}', '\u{2019}', '\u{201a}', '\u{201b}'];
const DOUBLE: [char; 4] = ['"', '\u{201c}', '\u{201d}', '\u{201e}'];

/// Every command in `text`, also those in brackets.
pub(crate) fn lines(text: &str) -> Option<Vec<Line>> {
    let mut reader = Reader {
        chars: text.chars().peekable(),
        out: Vec::new(),
        line: Line::default(),
        word: None,
        is_file: false,
    };
    reader.read()?;
    Some(reader.out)
}

struct Reader<'a> {
    chars: Peekable<Chars<'a>>,
    out: Vec<Line>,
    line: Line,
    word: Option<Word>,
    /// The next word is the one after `>`.
    is_file: bool,
}

impl Reader<'_> {
    fn word(&mut self) -> &mut Word {
        self.word.get_or_insert_with(|| Word {
            text: String::new(),
            fixed: true,
        })
    }

    fn push(&mut self, c: char) {
        self.word().text.push(c);
    }

    /// The shell puts in what it stands for.
    fn push_open(&mut self, c: char) {
        self.push(c);
        self.word().fixed = false;
    }

    fn end_word(&mut self) {
        if let Some(word) = self.word.take()
            && !std::mem::take(&mut self.is_file)
        {
            self.line.words.push(word);
        }
    }

    fn end_line(&mut self) {
        self.end_word();
        let line = std::mem::take(&mut self.line);
        if !line.words.is_empty() {
            self.out.push(line);
        }
    }

    fn read(&mut self) -> Option<()> {
        while let Some(c) = self.chars.next() {
            match c {
                '`' => match self.chars.next()? {
                    '\r' => {
                        self.chars.next_if_eq(&'\n');
                        self.end_word();
                    }
                    '\n' => self.end_word(),
                    c => self.push(c),
                },
                '\r' | '\n' | ';' | '|' | '&' => self.end_line(),
                c if c.is_whitespace() => self.end_word(),
                '#' if self.word.is_none() => {
                    while self.chars.next_if(|c| !['\r', '\n'].contains(c)).is_some() {}
                }
                '<' => {
                    self.chars.next_if_eq(&'#')?;
                    self.end_word();
                    let mut before = ' ';
                    loop {
                        let c = self.chars.next()?;
                        if (before, c) == ('#', '>') {
                            break;
                        }
                        before = c;
                    }
                }
                '>' => {
                    let stream = |w: &Word| w.text == "*" || w.text.parse::<u8>().is_ok();
                    if self.word.as_ref().is_some_and(stream) {
                        self.word = None;
                    }
                    self.end_word();
                    self.chars.next_if_eq(&'>');
                    if self.chars.next_if_eq(&'&').is_some() {
                        self.chars.next_if(char::is_ascii_digit)?;
                    } else {
                        self.is_file = true;
                    }
                }
                // `${a name}`
                '{' if self.word.as_ref().is_some_and(|w| w.text.ends_with('$')) => {
                    while self.chars.next()? != '}' {}
                }
                '(' | '{' => {
                    self.line.opened = true;
                    self.end_line();
                }
                ')' | '}' => {
                    self.line.closed = true;
                    self.end_line();
                    self.line = Line::default();
                }
                '@' if self.word.is_none() => match self.chars.peek() {
                    Some(quote) if SINGLE.contains(quote) || DOUBLE.contains(quote) => {
                        self.block()?;
                    }
                    _ => self.push_open('@'),
                },
                '$' | ',' => self.push_open(c),
                c if SINGLE.contains(&c) => self.single_quoted()?,
                c if DOUBLE.contains(&c) => self.double_quoted()?,
                c => {
                    self.push(c);
                    if self.word().text == "--%"
                        && self.chars.peek().is_none_or(|c| c.is_whitespace())
                    {
                        self.word = None;
                        self.as_it_is();
                    }
                }
            }
        }
        self.end_line();
        Some(())
    }

    fn single_quoted(&mut self) -> Option<()> {
        self.word();
        loop {
            let c = self.chars.next()?;
            // Two of them stand for one.
            if SINGLE.contains(&c) && self.chars.next_if(|c| SINGLE.contains(c)).is_none() {
                return Some(());
            }
            self.push(c);
        }
    }

    fn double_quoted(&mut self) -> Option<()> {
        self.word();
        loop {
            match self.chars.next()? {
                '`' => {
                    let c = self.chars.next()?;
                    self.push(c);
                }
                '$' if self.chars.peek() == Some(&'(') => return None,
                '$' => self.push_open('$'),
                c => {
                    if DOUBLE.contains(&c) && self.chars.next_if(|c| DOUBLE.contains(c)).is_none() {
                        return Some(());
                    }
                    self.push(c);
                }
            }
        }
    }

    /// `@'`, lines, and `'@` at the start of a line.
    fn block(&mut self) -> Option<()> {
        let quote = self.chars.next()?;
        let mut text = String::new();
        let end = |text: &str| {
            let mut last = text.chars().rev();
            last.next() == Some('@')
                && last.next().is_some_and(|c| match SINGLE.contains(&quote) {
                    true => SINGLE.contains(&c),
                    false => DOUBLE.contains(&c),
                })
                && last.next() == Some('\n')
        };
        while !end(&text) {
            text.push(self.chars.next()?);
        }
        if DOUBLE.contains(&quote) && text.contains("$(") {
            return None;
        }
        let fixed = SINGLE.contains(&quote) || !text.contains('$');
        text.truncate(text.rfind('\n').unwrap_or_default());
        let word = self.word();
        word.fixed &= fixed;
        word.text.push_str(&text);
        Some(())
    }

    /// After `--%` only the end of the line and `|` count, and `%NAME%`.
    fn as_it_is(&mut self) {
        let mut rest = String::new();
        while let Some(c) = self.chars.next_if(|c| !['\n', '|'].contains(c)) {
            rest.push(c);
        }
        let words = rest.replace('"', "");
        let words = words.split_whitespace().map(|w| Word {
            text: w.to_string(),
            fixed: !w.contains('%'),
        });
        self.line.words.extend(words);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each command as its words, joined with `|`. `~` is behind a word that the shell completes.
    fn split(text: &str) -> Option<Vec<String>> {
        let word = |w: &Word| format!("{}{}", w.text, if w.fixed { "" } else { "~" });
        let line = |l: &Line| l.words.iter().map(word).collect::<Vec<_>>().join("|");
        Some(lines(text)?.iter().map(line).collect())
    }

    /// What the real PowerShell 5.1 gave to a program.
    #[test]
    fn words_are_those_of_powershell() {
        for (text, wanted) in [
            ("& 'a b' -- `\nnpm test", &["a b|--|npm|test"][..]),
            ("a -- npm `\r\ntest", &["a|--|npm|test"]),
            ("a np`m te`st", &["a|npm|test"]),
            ("a # b\rc\r\nd", &["a", "c", "d"]),
            (
                "a \u{2018}npm\u{2019} \u{201c}te st\u{201c}",
                &["a|npm|te st"],
            ),
            ("a\u{a0}npm\u{a0}test", &["a|npm|test"]),
            ("a > out.txt -- npm 2>&1; b *>> c", &["a|--|npm", "b"]),
            ("a --% -- npm %OS% ; x", &["a|--|npm|%OS%~|;|x"]),
            ("a <# c #> b <# d #> a#b #c", &["a|b|a#b"]),
            ("a 'it''s' \"x\"\"y\" 'a'b", &["a|it's|x\"y|ab"]),
            ("a @'\nx 'y'\n$z\n'@ b", &["a|\nx 'y'\n$z|b"]),
            ("a $b @c d,e ${f g} \"$h\"", &["a|$b~|@c~|d,e~|$~|$h~"]),
            ("if ($x) { a } else { b }", &["if", "$x~", "a", "else", "b"]),
        ] {
            let wanted: Vec<String> = wanted.iter().map(|w| w.to_string()).collect();
            assert_eq!(split(text), Some(wanted), "{text}");
        }
        for text in ["a 'b", "a \"$(b)\"", "a `", "a < b", "a @'\nb"] {
            assert_eq!(split(text), None, "{text}");
        }
    }
}
