//! Splits a workflow step's shell text into the commands it runs.
//!
//! This is no shell. It knows quotes, comments, `;`, `&&`, `||`, `|`, line breaks, subshells,
//! `$(...)` and redirections, and gives up (`None`) on anything it might get wrong, such as a here
//! document or a function. The caller then takes the step for one that isn't clearly a check.

use std::iter::Peekable;
use std::str::Chars;

/// One command, without its quotes. A `$(...)` inside a word is written as `$()`, and the commands
/// in it are listed on their own.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Command {
    pub words: Vec<String>,
    /// The files that `>` and `>>` write to.
    pub writes: Vec<String>,
    /// No command, but the start (1) or end (-1) of a subshell or `$(...)`.
    pub scope: i8,
}

fn scope(scope: i8) -> Command {
    Command {
        scope,
        ..Command::default()
    }
}

/// Every command in `text`, also those in subshells and substitutions.
pub(crate) fn commands(text: &str) -> Option<Vec<Command>> {
    commands_in(text, 0)
}

/// More subshells in each other than this are not followed.
const MOST_NESTED: usize = 100;

fn commands_in(text: &str, deep: usize) -> Option<Vec<Command>> {
    let mut parser = Parser {
        chars: text.chars().peekable(),
        out: vec![],
        deep,
    };
    parser.list(false)?;
    Some(parser.out)
}

struct Parser<'a> {
    chars: Peekable<Chars<'a>>,
    out: Vec<Command>,
    deep: usize,
}

/// What the next word is.
#[derive(Clone, Copy, PartialEq)]
enum Next {
    Word,
    /// The target of `<`.
    Read,
    /// The target of `>`.
    Write,
    /// The target of `>&`, which can also be a number.
    WriteOrNumber,
}

/// The command that is being read.
struct Current {
    command: Command,
    word: Option<String>,
    next: Next,
}

impl Current {
    fn new() -> Current {
        Current {
            command: Command::default(),
            word: None,
            next: Next::Word,
        }
    }

    fn push(&mut self, text: &str) {
        self.word.get_or_insert_default().push_str(text);
    }

    fn end_word(&mut self) {
        let Some(word) = self.word.take() else { return };
        let number = word == "-" || word.chars().all(|c| c.is_ascii_digit());
        match self.next {
            Next::Word => self.command.words.push(word),
            Next::Read => {}
            Next::WriteOrNumber if number => {}
            Next::Write | Next::WriteOrNumber => self.command.writes.push(word),
        }
        self.next = Next::Word;
    }

    fn end_command(&mut self, out: &mut Vec<Command>) -> Option<()> {
        self.end_word();
        if self.next != Next::Word {
            return None;
        }
        let command = std::mem::take(&mut self.command);
        if command != Command::default() {
            out.push(command);
        }
        Some(())
    }

    /// `2` in `2>file` is no word of the command.
    fn before_redirection(&mut self) {
        let number = |w: &String| !w.is_empty() && w.chars().all(|c| c.is_ascii_digit());
        if self.word.as_ref().is_some_and(number) {
            self.word = None;
        }
        self.end_word();
    }
}

impl Parser<'_> {
    fn eat(&mut self, c: char) -> bool {
        self.chars.next_if_eq(&c).is_some()
    }

    /// Commands up to a `)`.
    fn nested(&mut self) -> Option<()> {
        self.deep += 1;
        if self.deep > MOST_NESTED {
            return None;
        }
        self.out.push(scope(1));
        self.list(true)?;
        self.deep -= 1;
        self.out.push(scope(-1));
        Some(())
    }

    /// Commands up to the end of the text, or up to the `)` that closes them.
    fn list(&mut self, nested: bool) -> Option<()> {
        let mut now = Current::new();
        loop {
            let Some(c) = self.chars.next() else {
                now.end_command(&mut self.out)?;
                return (!nested).then_some(());
            };
            match c {
                ' ' | '\t' | '\r' => now.end_word(),
                '\n' | ';' => now.end_command(&mut self.out)?,
                '&' if self.eat('>') => {
                    now.end_word();
                    self.eat('>');
                    now.next = Next::Write;
                }
                '&' => now.end_command(&mut self.out)?,
                '|' => {
                    self.eat('&');
                    now.end_command(&mut self.out)?;
                }
                '(' if now.word.is_none() && now.command == Command::default() => {
                    self.nested()?;
                }
                '(' => return None,
                ')' => {
                    now.end_command(&mut self.out)?;
                    return nested.then_some(());
                }
                '#' if now.word.is_none() => while self.chars.next_if(|c| *c != '\n').is_some() {},
                '\'' => {
                    now.push("");
                    loop {
                        match self.chars.next()? {
                            '\'' => break,
                            c => now.push(c.encode_utf8(&mut [0; 4])),
                        }
                    }
                }
                '"' => self.double_quoted(&mut now)?,
                '\\' => match self.chars.next()? {
                    '\n' => {}
                    c => now.push(c.encode_utf8(&mut [0; 4])),
                },
                '`' => self.backticks(&mut now)?,
                '$' => {
                    // `$'...'` has escapes of its own.
                    if self.chars.peek() == Some(&'\'') {
                        return None;
                    }
                    self.dollar(&mut now)?;
                }
                '<' => {
                    now.before_redirection();
                    if self.eat('(') {
                        self.nested()?;
                        now.push("$()");
                        continue;
                    }
                    if self.eat('<') && !self.eat('<') {
                        return None;
                    }
                    self.eat('&');
                    now.next = Next::Read;
                }
                '>' => {
                    now.before_redirection();
                    if self.eat('(') {
                        self.nested()?;
                        now.push("$()");
                        continue;
                    }
                    let _ = self.eat('>') || self.eat('|');
                    now.next = match self.eat('&') {
                        true => Next::WriteOrNumber,
                        false => Next::Write,
                    };
                }
                c => now.push(c.encode_utf8(&mut [0; 4])),
            }
        }
    }

    fn double_quoted(&mut self, now: &mut Current) -> Option<()> {
        now.push("");
        loop {
            match self.chars.next()? {
                '"' => return Some(()),
                '\\' => match self.chars.next()? {
                    '\n' => {}
                    c => {
                        // In front of any other letter it stays, as in `"C:\tools"`.
                        if !['$', '`', '"', '\\'].contains(&c) {
                            now.push("\\");
                        }
                        now.push(c.encode_utf8(&mut [0; 4]));
                    }
                },
                '`' => self.backticks(now)?,
                '$' => self.dollar(now)?,
                c => now.push(c.encode_utf8(&mut [0; 4])),
            }
        }
    }

    fn dollar(&mut self, now: &mut Current) -> Option<()> {
        if self.eat('(') {
            self.nested()?;
            now.push("$()");
        } else {
            now.push("$");
        }
        Some(())
    }

    fn backticks(&mut self, now: &mut Current) -> Option<()> {
        let mut inner = String::new();
        loop {
            match self.chars.next()? {
                '`' => break,
                '\\' => inner.push(self.chars.next()?),
                c => inner.push(c),
            }
        }
        if self.deep >= MOST_NESTED {
            return None;
        }
        self.out.push(scope(1));
        self.out.extend(commands_in(&inner, self.deep + 1)?);
        self.out.push(scope(-1));
        now.push("$()");
        Some(())
    }
}

/// The first line that `cmd`, with which preci starts a step on Windows, would read as other
/// commands than a shell does. It only knows `"`, so in `echo 'a & b'` it runs `b`, and it puts in
/// the value of `%X%`.
pub(crate) fn differs_in_cmd(text: &str) -> Option<&str> {
    // Whether each `$(` or `(` that is open stands inside of `"`.
    let mut open = vec![false];
    let mut single = false;
    text.lines().find(|line| {
        let mut cmd_quoted = false;
        let mut comment = false;
        let mut escaped = false;
        let mut before = ' ';
        let mut names = line.split('%').skip(1).collect::<Vec<_>>();
        names.pop();
        let variable = |n: &&str| n.starts_with(|c: char| c.is_ascii_alphabetic());
        if names.iter().any(variable) {
            return true;
        }
        for c in line.chars() {
            let quoted = *open.last().expect("never empty");
            let literal = single || comment || escaped || quoted;
            if literal && !cmd_quoted && "&|<>".contains(c) {
                return true;
            }
            if c == '"' {
                cmd_quoted = !cmd_quoted;
            }
            if comment {
                continue;
            }
            let was_escaped = std::mem::take(&mut escaped);
            match c {
                _ if was_escaped => {}
                '\'' if !quoted => single = !single,
                _ if single => {}
                '\\' => escaped = true,
                '"' => *open.last_mut().expect("never empty") = !quoted,
                '(' if !quoted || before == '$' => open.push(false),
                ')' if !quoted && open.len() > 1 => {
                    open.pop();
                }
                '#' if !quoted && before.is_whitespace() => comment = true,
                _ => {}
            }
            before = c;
        }
        false
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each command as its words, joined with `|`, and its files after `>`.
    fn split(text: &str) -> Option<Vec<String>> {
        let all = commands(text)?;
        Some(
            all.iter()
                .filter(|c| c.scope == 0)
                .map(|c| {
                    let mut s = c.words.join("|");
                    c.writes.iter().for_each(|w| s.push_str(&format!(">{w}")));
                    s
                })
                .collect(),
        )
    }

    #[test]
    fn commands_are_split_as_a_shell_does() {
        let cases: [(&str, &[&str]); 13] = [
            (r#""C:\a b\c.exe" "x\"\$y""#, &[r#"C:\a b\c.exe|x"$y"#]),
            (
                "npm ci\nnpm test -- 'a b' # no; not this",
                &["npm|ci", "npm|test|--|a b"],
            ),
            ("a && b || c; d & e | f", &["a", "b", "c", "d", "e", "f"]),
            ("cargo test \\\n  --workspace", &["cargo|test|--workspace"]),
            ("a 2>&1 >out.txt 2> /dev/null", &["a>out.txt>/dev/null"]),
            ("a &>> log < in", &["a>log"]),
            ("(cd dist && b) > x", &["cd|dist", "b", ">x"]),
            ("x=$(git push) y", &["git|push", "x=$()|y"]),
            (
                "echo \"now `rm x` and $(rm y)\"",
                &["rm|x", "rm|y", "echo|now $() and $()"],
            ),
            ("bash <(curl u)", &["curl|u", "bash|$()"]),
            ("echo a#b \"#c\" ''", &["echo|a#b|#c|"]),
            ("grep x <<<\"$y\"", &["grep|x"]),
            ("echo 2 >f", &["echo|2>f"]),
        ];
        for (text, want) in cases {
            let want = want.iter().map(|w| (*w).to_string()).collect();
            assert_eq!(split(text), Some(want), "{text}");
        }
    }

    #[test]
    fn what_it_cannot_read_is_not_guessed() {
        for text in [
            "cat <<EOF\nrm -rf /\nEOF",
            "f() { rm x; }",
            "echo 'open",
            "echo \"open",
            "(a",
            "a)",
            "echo $'\\'' ; b",
            "a >",
            "case x in x) a;; esac",
        ] {
            assert_eq!(split(text), None, "{text}");
        }
        // Deeper than the stack: that can't be caught, and the hook of a push would be gone.
        for (open, close) in [("( ", " )"), ("$(", ")"), ("\"$(", ")\""), ("<(", ")")] {
            let text = format!("{}:{}", open.repeat(20_000), close.repeat(20_000));
            assert_eq!(split(&text), None, "{open}");
        }
        assert!(split(&format!("{}a{}", "(".repeat(90), ")".repeat(90))).is_some());
    }
}
