//! Whether a permission rule could be about a command.
//!
//! Claude Code compares a rule with the text that Claude writes. preci only gets what the shell made of
//! that text. So whatever a shell replaces stands for anything here: `$X`, `~`, `{a,b}`.

use regex::{Regex, RegexBuilder};

/// Whatever a shell can put there, also nothing.
const ANY: char = '\u{e000}';
/// The same, and it starts as the path of a home or of the root does.
const PLACE: char = '\u{e001}';

/// What ends a command or sends its output away. Each has a letter that stands for it between quotes.
const OPERATORS: [(char, char); 5] = [
    ('|', '\u{e002}'),
    ('&', '\u{e003}'),
    (';', '\u{e004}'),
    ('<', '\u{e005}'),
    ('>', '\u{e006}'),
];

/// One command of a rule.
#[derive(Debug)]
pub(super) struct Pattern {
    whole: Regex,
    /// The program, to be looked for in code. `None` when the rule names none.
    program: Option<Regex>,
    of_powershell: bool,
    /// Whether there is something in it that a shell replaces.
    pub replaced: bool,
}

/// The commands that the text in the brackets of a rule is about. None for a rule about all commands,
/// and for one about an operator, as `* | sh`: Claude Code sees the line that has the operator.
/// `None` when nobody can say where a command in it ends.
pub(super) fn read(text: &str, of_powershell: bool) -> Option<Vec<Pattern>> {
    let commands = commands_in(&expand(&hide_quoted(text, of_powershell)?));
    let alone = commands.len() == 1;
    let commands = commands.iter().map(|command| {
        let shown = |c| OPERATORS.iter().find(|(_, hidden)| *hidden == c);
        let command = command.chars().map(|c| shown(c).map_or(c, |(c, _)| *c));
        Pattern::new(&command.collect::<String>(), alone, of_powershell)
    });
    Some(commands.collect())
}

/// `text` with other letters for the operators between quotes: those don't end a command. `None` when
/// there is one behind a quote that never closes.
fn hide_quoted(text: &str, of_powershell: bool) -> Option<String> {
    let escape = if of_powershell { '`' } else { '\\' };
    let mut out = String::new();
    let (mut open, mut hidden) = (None, false);
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        match c {
            _ if c == escape && open != Some('\'') => {
                out.push(c);
                out.extend(chars.next());
                continue;
            }
            '"' | '\'' if open == Some(c) => open = None,
            '"' | '\'' if open.is_none() => (open, hidden) = (Some(c), false),
            _ => {}
        }
        let operator = OPERATORS.iter().find(|(operator, _)| *operator == c);
        out.push(match (open, operator) {
            (Some(_), Some((_, other))) => {
                hidden = true;
                *other
            }
            (Some(_), None) if c == '\n' => ' ',
            _ => c,
        });
    }
    (open.is_none() || !hidden).then_some(out)
}

impl Pattern {
    fn new(command: &str, alone: bool, of_powershell: bool) -> Pattern {
        let command = match command.strip_suffix(":*") {
            Some(start) => format!("{start} *"),
            None => command.to_string(),
        };
        let mut command = simple(&command);
        if of_powershell {
            command = with_cmdlet(&command);
        }
        let program = command.split(' ').next().unwrap_or_default();
        let known = program.split(['*', ANY, PLACE]).next().unwrap_or_default();
        let name = known.rsplit('/').next().unwrap_or_default();
        let end = if known == program { r"\b" } else { "" };
        let found = format!(r"\b{}{end}", regex::escape(name));
        // More words behind it don't make another command of it. But the `sh` of `curl * | sh` is not
        // about `sh build.sh`.
        let (whole, more) = match command.strip_suffix(" *") {
            Some(start) => (start, true),
            None => (command.as_str(), alone),
        };
        let mut text = String::from("^");
        for c in whole.chars() {
            match c {
                '*' => text.push_str(".*"),
                // `npm $X test` is `npm test` when there is no X.
                ANY if text.ends_with(' ') => {
                    text.pop();
                    text.push_str("(?: .*)?");
                }
                ANY => text.push_str(".*"),
                PLACE => text.push_str("(?:[/~$]|[a-z]:).*"),
                c => text.push_str(&regex::escape(&c.to_string())),
            }
        }
        text.push_str(if more { "(?: .*)?$" } else { "$" });
        Pattern {
            whole: regex(&text),
            program: (!name.is_empty()).then(|| regex(&found)),
            of_powershell,
            replaced: command.contains([ANY, PLACE]),
        }
    }

    pub fn is_about(&self, forms: &[String]) -> bool {
        forms.iter().any(|form| {
            let form = simple(form).replace('\\', "/");
            let form = form.trim_start_matches("& ");
            self.whole.is_match(form)
                || self.of_powershell && self.whole.is_match(&with_cmdlet(form))
        })
    }

    /// Whether the program stands in this code as a word.
    pub fn is_named_in(&self, code: &str) -> bool {
        self.program.as_ref().is_some_and(|p| p.is_match(code))
    }
}

/// All in it is escaped, so only its length can be wrong. Then it stands for anything.
fn regex(text: &str) -> Regex {
    let mut builder = RegexBuilder::new(text);
    let built = builder
        .case_insensitive(true)
        .dot_matches_new_line(true)
        .build();
    built.unwrap_or_else(|_| Regex::new("").expect("is empty"))
}

pub(super) fn simple(text: &str) -> String {
    let text = text.replace(['\'', '"'], "");
    let words: Vec<&str> = text.split_whitespace().collect();
    words.join(" ").to_lowercase()
}

/// `text` with [`ANY`] and [`PLACE`] for what a shell replaces.
fn expand(text: &str) -> String {
    let all: Vec<char> = text.chars().collect();
    let mut out = String::new();
    let mut at = 0;
    let is_space = |c: &char| c.is_whitespace();
    // Where the next of `ends` is, or the end.
    let until = |from: usize, ends: &dyn Fn(&char) -> bool| {
        let rest = all.get(from..).unwrap_or_default();
        from + rest.iter().position(ends).unwrap_or(rest.len())
    };
    while at < all.len() {
        let before = out.trim_end_matches(['"', '\'']);
        let starts = before.is_empty() || before.ends_with([' ', '\t', '\n', '=']);
        let next = all.get(at + 1).copied().unwrap_or(' ');
        let word_end = until(at, &is_space);
        let word: String = all[at..word_end].iter().collect();
        let variable = |name: &[char]| if starts && is_home(name) { PLACE } else { ANY };
        let (stands_for, end) = match all[at] {
            '\\' => (ANY, at + 2),
            '`' => match until(at + 1, &|c| *c == '`') {
                end if end < all.len() => (ANY, end + 1),
                _ => (ANY, word_end),
            },
            '$' if next == '(' => (ANY, closing(&all, at + 1)),
            '$' if next == '{' => {
                let end = until(at, &|c| *c == '}');
                (variable(&all[(at + 2).min(end)..end]), end + 1)
            }
            '$' if next.is_ascii_alphabetic() || next == '_' => {
                let in_name = |c: &char| c.is_ascii_alphanumeric() || "_:".contains(*c);
                let end = until(at + 1, &|c| !in_name(c));
                (variable(&all[at + 1..end]), end)
            }
            '$' | '?' => (ANY, word_end),
            '[' if word.contains(']') => (ANY, word_end),
            '{' if word.len() > 1 => (ANY, word_end),
            '~' if starts => (
                PLACE,
                until(at, &|c| c.is_whitespace() || "/*\"'".contains(*c)),
            ),
            // The bash of git makes `C:/x` of `/c/x`, and the folder of git of `/usr`.
            '/' if starts && cfg!(windows) => {
                let name = until(at, &|c| *c != '/');
                (
                    PLACE,
                    until(name, &|c| c.is_whitespace() || "/*\"'".contains(*c)),
                )
            }
            c => {
                out.push(c);
                at += 1;
                continue;
            }
        };
        out.push(stands_for);
        at = end;
    }
    out
}

fn is_home(name: &[char]) -> bool {
    let name = name.iter().collect::<String>().to_lowercase();
    let name = name.strip_prefix("env:").unwrap_or(&name);
    ["home", "pwd", "userprofile"].contains(&name)
}

/// Behind the bracket that closes the one at `open`.
fn closing(all: &[char], open: usize) -> usize {
    let mut depth = 0;
    for (at, c) in all.iter().enumerate().skip(open) {
        match c {
            '(' => depth += 1,
            ')' => depth -= 1,
            _ => {}
        }
        if depth == 0 {
            return at + 1;
        }
    }
    all.len()
}

/// The commands in a pattern, without what a shell keeps to itself: `CI=1` in front, `> x`, and `&&`
/// or `|` between two. preci sees none of these.
fn commands_in(pattern: &str) -> Vec<String> {
    let mut parts = vec![String::new()];
    let mut chars = pattern.chars().peekable();
    while let Some(c) = chars.next() {
        let part = parts.last_mut().expect("never empty");
        match c {
            '|' | '&' | ';' | '\n' if chars.peek() != Some(&'>') => parts.push(String::new()),
            '>' | '<' | '&' | '|' => {
                // `2>&1`: the number in front belongs to it, and so does the next word.
                part.truncate(part.trim_end_matches(|c: char| c.is_ascii_digit()).len());
                while chars.next_if(|c| "<>&| ".contains(*c)).is_some() {}
                let mut target = String::new();
                while let Some(c) = chars.next_if(|c| !" |&;<>\n".contains(*c)) {
                    target.push(c);
                }
                // This one can stand for more words.
                if target.contains(['*', ANY]) {
                    part.push_str(" *");
                }
            }
            c => part.push(c),
        }
    }
    // Claude Code finds this one in the line that has `preci --`, too.
    if parts.len() > 1 && parts[0].trim_start().starts_with('*') {
        return Vec::new();
    }
    let parts = parts.iter().map(|part| without_variables(part));
    parts
        .filter(|part| {
            !part
                .trim_matches([' ', ':', '*', '"', '\'', '{', '}', ANY])
                .is_empty()
        })
        .collect()
}

/// `npm test` for `CI=1 X='a b' npm test`.
fn without_variables(part: &str) -> String {
    let mut rest = part.trim();
    while let Some((name, value)) = rest.split_once('=') {
        let is_name = |c: char| c.is_ascii_alphanumeric() || c == '_';
        if name.is_empty() || !name.chars().all(is_name) {
            break;
        }
        let end = match value.chars().next() {
            Some(quote @ ('"' | '\'')) => value[1..].find(quote).map(|at| at + 2),
            _ => value.find(' '),
        };
        rest = end.map_or("", |at| value[at..].trim_start());
    }
    rest.to_string()
}

/// The names that PowerShell 5.1 and 7 have for a command: first the real one, then the others. From
/// `Get-Alias` of 5.1, and `Get-Error` from the source of 7.
const NAMES: [&str; 122] = [
    "add-content ac",
    "add-pssnapin asnp",
    "clear-content clc",
    "clear-history clhy",
    "clear-host clear cls",
    "clear-item cli",
    "clear-itemproperty clp",
    "clear-variable clv",
    "compare-object compare diff",
    "connect-pssession cnsn",
    "convert-path cvpa",
    "convertfrom-string cfs",
    "copy-item copy cp cpi",
    "copy-itemproperty cpp",
    "disable-psbreakpoint dbp",
    "disconnect-pssession dnsn",
    "enable-psbreakpoint ebp",
    "enter-pssession etsn",
    "exit-pssession exsn",
    "export-alias epal",
    "export-csv epcsv",
    "export-pssession epsn",
    "foreach-object % foreach",
    "format-custom fc",
    "format-hex fhx",
    "format-list fl",
    "format-table ft",
    "format-wide fw",
    "get-alias gal",
    "get-childitem dir gci ls",
    "get-command gcm",
    "get-content cat gc type",
    "get-error gerr",
    "get-history ghy h history",
    "get-item gi",
    "get-itemproperty gp",
    "get-itempropertyvalue gpv",
    "get-job gjb",
    "get-location gl pwd",
    "get-member gm",
    "get-module gmo",
    "get-process gps ps",
    "get-psbreakpoint gbp",
    "get-pscallstack gcs",
    "get-psdrive gdr",
    "get-pssession gsn",
    "get-pssnapin gsnp",
    "get-service gsv",
    "get-unique gu",
    "get-variable gv",
    "get-wmiobject gwmi",
    "group-object group",
    "help man",
    "import-alias ipal",
    "import-csv ipcsv",
    "import-module ipmo",
    "import-pssession ipsn",
    "invoke-command icm",
    "invoke-expression iex",
    "invoke-history ihy r",
    "invoke-item ii",
    "invoke-restmethod irm",
    "invoke-webrequest curl iwr wget",
    "invoke-wmimethod iwmi",
    "measure-object measure",
    "mkdir md",
    "move-item mi move mv",
    "move-itemproperty mp",
    "new-alias nal",
    "new-item ni",
    "new-module nmo",
    "new-psdrive mount ndr",
    "new-pssession nsn",
    "new-pssessionconfigurationfile npssc",
    "new-variable nv",
    "out-gridview ogv",
    "out-host oh",
    "out-printer lp",
    "pop-location popd",
    "powershell_ise.exe ise",
    "push-location pushd",
    "receive-job rcjb",
    "receive-pssession rcsn",
    "remove-item del erase rd ri rm rmdir",
    "remove-itemproperty rp",
    "remove-job rjb",
    "remove-module rmo",
    "remove-psbreakpoint rbp",
    "remove-psdrive rdr",
    "remove-pssession rsn",
    "remove-pssnapin rsnp",
    "remove-variable rv",
    "remove-wmiobject rwmi",
    "rename-item ren rni",
    "rename-itemproperty rnp",
    "resolve-path rvpa",
    "resume-job rujb",
    "select-object select",
    "select-string sls",
    "set-alias sal",
    "set-content sc",
    "set-item si",
    "set-itemproperty sp",
    "set-location cd chdir sl",
    "set-psbreakpoint sbp",
    "set-variable set sv",
    "set-wmiinstance swmi",
    "show-command shcm",
    "sort-object sort",
    "start-job sajb",
    "start-process saps start",
    "start-service sasv",
    "start-sleep sleep",
    "stop-job spjb",
    "stop-process kill spps",
    "stop-service spsv",
    "suspend-job sujb",
    "tee-object tee",
    "trace-command trcm",
    "wait-job wjb",
    "where-object ? where",
    "write-output echo write",
];

/// `remove-item x` for `rm x`.
fn with_cmdlet(command: &str) -> String {
    let (first, rest) = command.split_once(' ').unwrap_or((command, ""));
    let all = NAMES
        .iter()
        .map(|names| names.split(' ').collect::<Vec<_>>());
    let real = all
        .filter(|names| names.contains(&first))
        .map(|n| n[0])
        .next();
    format!("{} {rest}", real.unwrap_or(first))
        .trim_end()
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn about(rule: &str, command: &str) -> bool {
        let forms = [command.to_string()];
        let patterns = read(rule, false).unwrap();
        patterns.iter().any(|p| p.is_about(&forms))
    }

    #[test]
    fn a_rule_is_about_whole_words() {
        for (rule, command, expected) in [
            ("npm test", "npm test", true),
            ("npm test", "npm test -- x", true),
            ("npm test", "npm tests", false),
            ("npm test:*", "npm test -- x", true),
            ("npm test *", "npm test", true),
            ("npm test *", "npm tests", false),
            ("npm test*", "npm tests", true),
            ("NPM  test", "npm test", true),
            ("* test", "npm test", true),
            ("* --force", "npm test", false),
            ("* --force", "npm test --force", true),
            ("npm * x", "npm test", false),
            ("npm * x:*", "npm test x y", true),
            ("npm run*", "npm test", false),
            ("'npm' test", "npm test", true),
            (r"npm test \*", "npm test *", true),
            (r"npm \test", "npm test", true),
            (r"cargo \*", "npm test", false),
            ("curl * | sh", "curl x", true),
            ("curl * | sh", "sh", true),
            ("curl * | sh", "sh build.sh", false),
        ] {
            assert_eq!(about(rule, command), expected, "{rule}: {command}");
        }
    }

    #[test]
    fn what_a_shell_replaces_stands_for_anything() {
        for (rule, command, expected) in [
            ("rm ~/*", "rm /home/a/x", true),
            ("rm ~/*", "rm C:\\Users\\a\\x", true),
            ("rm ~/*", "rm build", false),
            ("rm ~a/*", "rm /home/a/x", true),
            ("rm a~/b", "rm a~/b", true),
            ("rm $env:USERPROFILE/*", "rm c:/x/y", true),
            ("rm ${HOME", "rm /x", true),
            ("rm $X/b", "rm a/b", true),
            ("rm $X/b", "rm a/c", false),
            ("rm $", "rm x", true),
            ("rm $(a (b) c) d", "rm x y d", true),
            ("rm $(a", "rm x y", true),
            ("rm {a,b} c", "rm a b c", true),
            ("rm a[bc] d", "rm ab ac d", true),
            ("[ -f *", "npm test", false),
            ("rm \\", "rm x", true),
            ("rm `", "rm x", true),
        ] {
            assert_eq!(about(rule, command), expected, "{rule}: {command}");
        }
        assert_eq!(about("rm /c/x", "rm C:/x"), cfg!(windows));
        assert_eq!(about("rm /*", "rm C:/x"), cfg!(windows));
        assert!(!about("rm /*", "rm build/x"));
    }

    #[test]
    fn a_rule_is_compared_without_what_a_shell_keeps_to_itself() {
        for (rule, commands) in [
            ("npm test", &["npm test"][..]),
            ("CI=1 npm test", &["npm test"]),
            ("CI=1 X='a b' npm *", &["npm *"]),
            ("CI=1 *", &[]),
            ("CI=1", &[]),
            ("npm * > *", &["npm *  *"]),
            ("npm test 2>&1*", &["npm test  *"]),
            ("npm test &> x", &["npm test"]),
            ("npm test > a b", &["npm test  b"]),
            ("npm test >> a | tee *", &["npm test", "tee *"]),
            ("cd web && npm test", &["cd web", "npm test"]),
            ("cd web; *", &["cd web"]),
            ("npm run a=b", &["npm run a=b"]),
            ("* | sh", &[]),
            ("curl * | sh", &["curl *", "sh"]),
        ] {
            assert_eq!(commands_in(rule), commands, "{rule}");
        }
        for rule in ["*", ":*", "*;*", "> /dev/sda*", "$(*", "", " & *"] {
            assert!(read(rule, true).unwrap().is_empty(), "{rule}");
        }
    }

    #[test]
    fn powershell_has_more_names_for_a_command() {
        let about = |rule: &str, command: &str| {
            let forms = [command.to_string()];
            let patterns = read(rule, true).unwrap();
            patterns.iter().any(|p| p.is_about(&forms))
        };
        assert!(about("Remove-Item *", "rm -rf x"));
        assert!(about("rmdir *", "Remove-Item x"));
        assert!(about("Remove-*", "del x"));
        assert!(!about("Remove-Item *", "rmx"));
        for names in NAMES {
            assert_eq!(names, names.to_lowercase());
        }
    }
}
