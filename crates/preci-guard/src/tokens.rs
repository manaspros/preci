//! Whether two versions of a source file differ only in what a formatter may change: white space,
//! the kind of quotes, trailing commas and, in JavaScript, semicolons. Everything else counts, also
//! white space inside a text. When this can't tell, the answer is that they differ.

/// Where `before` first says something else than `after`, as a line of `before`. `None` when only
/// the layout differs.
pub fn differs_at(path: &str, before: &str, after: &str) -> Option<u32> {
    let (before, after) = (before.replace("\r\n", "\n"), after.replace("\r\n", "\n"));
    if before == after {
        return None;
    }
    let Some(lang) = Lang::of(path) else {
        let same = before
            .lines()
            .zip(after.lines())
            .take_while(|(a, b)| a == b);
        return Some(same.count() as u32 + 1);
    };
    let (old, new) = (lang.tokens(&before), lang.tokens(&after));
    let same = old.iter().zip(&new).take_while(|(a, b)| a.0 == b.0).count();
    if same == old.len() && same == new.len() {
        return None;
    }
    let at = old.get(same).or(old.last());
    Some(at.map_or(1, |(_, line)| *line))
}

/// A bracket after one of these starts a value, not the arguments of a call.
const PYTHON_KEYWORDS: [&str; 20] = [
    "and", "assert", "await", "case", "del", "elif", "else", "except", "for", "from", "if", "in",
    "is", "lambda", "not", "or", "raise", "return", "while", "yield",
];

#[derive(Debug, Clone, PartialEq, Eq)]
enum Token {
    Word(String),
    Sign(char),
    /// The kind of quote, where that means something, and what is between them.
    Text(char, String),
    Comment(String),
    /// The end of a line, where that ends a statement.
    Line,
    /// How deep the next line is, where that means something: one more, or this many fewer.
    Deeper,
    Back,
}

#[derive(Clone, Copy, Default)]
struct Lang {
    /// `'a'` and `"a"` are the same.
    any_quote: bool,
    /// `;` at the end of a statement may be left out.
    free_semicolons: bool,
    /// `#` starts a comment, not `//`.
    hash_comments: bool,
    /// A new line ends a statement.
    lines: bool,
    /// The indentation has a meaning.
    indents: bool,
    /// `'a'` is one character, and `'a` can stand alone.
    chars: bool,
}

impl Lang {
    /// `None` for files whose white space may mean anything, such as YAML and plain text.
    fn of(path: &str) -> Option<Lang> {
        let ext = path.rsplit_once('.')?.1.to_ascii_lowercase();
        let none = Lang::default();
        Some(match ext.as_str() {
            "js" | "jsx" | "mjs" | "cjs" | "ts" | "tsx" | "mts" | "cts" => Lang {
                any_quote: true,
                free_semicolons: true,
                ..none
            },
            "py" | "pyi" => Lang {
                any_quote: true,
                hash_comments: true,
                lines: true,
                indents: true,
                ..none
            },
            "rb" => Lang {
                hash_comments: true,
                lines: true,
                ..none
            },
            "go" | "kt" | "kts" | "swift" | "scala" => Lang {
                lines: true,
                chars: true,
                ..none
            },
            "rs" | "java" | "cs" | "c" | "h" | "cc" | "cpp" | "hpp" => Lang {
                chars: true,
                ..none
            },
            "json" | "dart" => none,
            _ => return None,
        })
    }

    fn tokens(self, text: &str) -> Vec<(Token, u32)> {
        let chars: Vec<char> = text.chars().collect();
        let mut read = Reader {
            lang: self,
            out: Vec::new(),
            line: 1,
            open: Vec::new(),
            indents: vec![0],
        };
        let mut i = 0;
        let mut fresh = true;
        while i < chars.len() {
            if fresh && self.indents && read.open.is_empty() {
                let width = chars[i..].iter().take_while(|c| matches!(c, ' ' | '\t'));
                let width = width.count();
                let next = chars.get(i + width);
                if !matches!(next, None | Some('\n' | '#')) {
                    read.indent(width);
                }
            }
            fresh = false;
            let c = chars[i];
            match c {
                '\n' => {
                    if self.lines && read.open.is_empty() {
                        read.end_line();
                    }
                    read.line += 1;
                    fresh = true;
                    i += 1;
                }
                '\\' if chars.get(i + 1) == Some(&'\n') => {
                    read.line += 1;
                    i += 2;
                }
                _ if c.is_whitespace() => i += 1,
                _ if self.comment_at(&chars[i..]) => {
                    let len = chars[i..].iter().take_while(|c| **c != '\n').count();
                    let said: String = chars[i..i + len].iter().collect();
                    let said = said.split_whitespace().collect::<Vec<_>>().join(" ");
                    read.push(Token::Comment(said));
                    i += len;
                }
                '"' | '\'' | '`' => i = read.quoted(&chars, i),
                _ if c.is_alphanumeric() || c == '_' || c == '$' => {
                    let len = chars[i..]
                        .iter()
                        .take_while(|c| c.is_alphanumeric() || matches!(c, '_' | '$'))
                        .count();
                    let word: String = chars[i..i + len].iter().collect();
                    let raw = matches!(word.as_str(), "r" | "br") && self.chars;
                    read.push(Token::Word(word));
                    i += len;
                    if raw {
                        i = read.raw(&chars, i);
                    }
                }
                _ => {
                    read.sign(c);
                    i += 1;
                }
            }
        }
        if self.lines {
            read.end_line();
        }
        read.out
    }

    fn comment_at(self, rest: &[char]) -> bool {
        match self.hash_comments {
            true => rest[0] == '#',
            false => rest.starts_with(&['/', '/']),
        }
    }
}

struct Reader {
    lang: Lang,
    out: Vec<(Token, u32)>,
    line: u32,
    /// The open brackets: whether a comma before the end can be dropped even when it is the only
    /// one, and how many there were.
    open: Vec<(bool, usize)>,
    indents: Vec<usize>,
}

impl Reader {
    fn push(&mut self, token: Token) {
        self.out.push((token, self.line));
    }

    fn last(&self) -> Option<&Token> {
        self.out.last().map(|(t, _)| t)
    }

    fn end_line(&mut self) {
        if !matches!(self.last(), None | Some(Token::Line)) {
            self.push(Token::Line);
        }
    }

    fn indent(&mut self, width: usize) {
        while self.indents.last().is_some_and(|was| *was > width) {
            self.indents.pop();
            self.push(Token::Back);
        }
        if self.indents.last().is_none_or(|was| *was < width) {
            self.indents.push(width);
            self.push(Token::Deeper);
        }
    }

    fn sign(&mut self, c: char) {
        match c {
            '(' | '[' | '{' => {
                // `f(1,)` is `f(1)`, but `(1,)` is a list of one where `(1)` is a number.
                let call = match self.last() {
                    // `assert (x,)` always holds.
                    Some(Token::Word(word)) => {
                        !(self.lang.indents && PYTHON_KEYWORDS.contains(&word.as_str()))
                    }
                    last => matches!(last, Some(Token::Sign(')' | ']' | '!' | '>'))),
                };
                self.open.push((c != '(' || call, 0));
            }
            ',' => {
                if let Some((_, commas)) = self.open.last_mut() {
                    *commas += 1;
                }
            }
            ')' | ']' | '}' => {
                let (free, commas) = self.open.pop().unwrap_or((false, 0));
                if (free || commas > 1) && self.last() == Some(&Token::Sign(',')) {
                    self.out.pop();
                }
            }
            ';' if self.lang.free_semicolons => return,
            _ => {}
        }
        self.push(Token::Sign(c));
    }

    /// Read the rest of `r#"a "b""#`, when that is what starts at `i`.
    fn raw(&mut self, chars: &[char], i: usize) -> usize {
        let hashes = chars[i..].iter().take_while(|c| **c == '#').count();
        if chars.get(i + hashes) != Some(&'"') {
            return i;
        }
        let end: Vec<char> = std::iter::once('"')
            .chain(std::iter::repeat_n('#', hashes))
            .collect();
        let start = i + hashes + 1;
        let Some(len) = chars[start..].windows(end.len()).position(|w| w == end) else {
            return i;
        };
        let said: String = chars[start..start + len].iter().collect();
        let lines = said.matches('\n').count() as u32;
        self.push(Token::Text('"', said));
        self.line += lines;
        start + len + end.len()
    }

    /// Read the text that starts at `i`, and return where it ends.
    fn quoted(&mut self, chars: &[char], i: usize) -> usize {
        let quote = chars[i];
        let long = quote != '`' && chars[i..].starts_with(&[quote; 3]) && self.lang.indents;
        let width = if long { 3 } else { 1 };
        let mut said = String::new();
        let mut at = i + width;
        let mut lines = 0;
        loop {
            match chars.get(at) {
                // Not a text, then: a lifetime in Rust, or an apostrophe between words.
                None => break,
                Some('\n') if !long && quote != '`' && self.lang.any_quote => break,
                Some('\\') if chars.get(at + 1).is_some() => {
                    let next = chars[at + 1];
                    if !matches!(next, '"' | '\'') {
                        said.push('\\');
                    }
                    said.push(next);
                    lines += u32::from(next == '\n');
                    at += 2;
                }
                Some(c) if *c == quote && (!long || chars[at..].starts_with(&[quote; 3])) => {
                    let kind = match quote {
                        '`' => '`',
                        _ if self.lang.any_quote => '"',
                        _ => quote,
                    };
                    self.push(Token::Text(kind, said));
                    self.line += lines;
                    return at + width;
                }
                Some(c) => {
                    let one = said.is_empty() || (said.starts_with('\\') && said.len() < 12);
                    if quote == '\'' && self.lang.chars && !one {
                        break;
                    }
                    said.push(*c);
                    lines += u32::from(*c == '\n');
                    at += 1;
                }
            }
        }
        self.push(Token::Sign(quote));
        i + 1
    }
}

#[cfg(test)]
mod tests {
    use super::differs_at;

    #[track_caller]
    fn same(path: &str, a: &str, b: &str) {
        assert_eq!(differs_at(path, a, b), None, "{path}\n{a}\n{b}");
    }

    #[track_caller]
    fn other(path: &str, a: &str, b: &str) {
        assert!(differs_at(path, a, b).is_some(), "{path}\n{a}\n{b}");
        assert!(differs_at(path, b, a).is_some(), "{path}\n{b}\n{a}");
    }

    #[test]
    fn what_formatters_change_is_layout() {
        same("a.js", "f('a', 1)\n", "f(\n  \"a\",\n  1,\n);\r\n");
        same("a.js", "f('it\\'s')", "f(\"it's\")");
        same("a.js", "x = {a: 1}", "x = {\n  a: 1,\n};\n");
        same("a.py", "if a:\n  f('x')\n", "if a:\n    f(\"x\")\n\n");
        same("a.py", "f(a, b)\n", "f(\n    a,\n    b,\n)\n");
        same("a.rs", "f(a,b);", "f(\n    a,\n    b,\n);");
        same(
            "a.rs",
            "fn f<'a>(x: &'a str) {}",
            "fn f<'a>(\n    x: &'a str,\n) {\n}",
        );
        same("a.go", "a\tb\n\n\nc\n", "a b\n\nc\n");
    }

    #[test]
    fn everything_else_counts() {
        other("a.js", "f('a b')", "f('ab')");
        other("a.js", "f('1')", "f(1)");
        other("a.js", "f(1)", "f(10)");
        other("a.js", "// a\nf()", "// a f()");
        other("a.js", "f(`a  b`)", "f(`a b`)");
        other("a.py", "if a:\n  b()\n  c()\n", "if a:\n  b()\nc()\n");
        other("a.py", "x = (1,)", "x = (1)");
        other("a.py", "assert (x,)", "assert (x)");
        other("a.py", "return (x,)", "return (x)");
        other("a.py", "a in (x,)", "a in (x)");
        other("a.py", "a\nb\n", "a b\n");
        other("a.rs", "f('a')", "f(\"a\")");
        other("a.rs", "r#\"a \"b  c\"\"#", "r#\"a \"b c\"\"#");
        other("a.rb", "f('a b')", "f('a  b')");
        other("a.rs", "{ a; }", "{ a }");
        other("a.yml", "a:\n  b: 1\n", "a:\nb: 1\n");
        other("a.txt", "a b", "a  b");
    }

    #[test]
    fn it_names_the_line_of_the_old_text() {
        assert_eq!(differs_at("a.js", "a\nb\nc\n", "a\nb\nd\n"), Some(3));
        assert_eq!(differs_at("a.js", "`x\ny`\nb\n", "`x\ny`\nc\n"), Some(3));
    }
}
