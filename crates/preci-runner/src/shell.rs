//! How the text of a check with `shell: true` starts. This is the only place that decides it.
//!
//! A text with several lines runs as a workflow step does on GitHub: in bash, and it ends at the
//! first line that fails. `cmd` would run its first line only, and `sh -c` would report how the
//! last one went, so a failure before that would pass.
//!
//! A text of one line runs in the system's own shell. On Windows that is `cmd`, unless the line is
//! written for another shell.
//!
//! On Windows `bash` always means git's, however a check names it: the first one in the PATH is often
//! WSL's, and a check that passes there says nothing about this computer.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};

use preci_core::report::NotStarted;

type Env = BTreeMap<OsString, OsString>;

/// Holds the text on its way into bash on Windows. As an argument it would be read by two sets of
/// rules for quotes and backslashes, and `\\` arrives as something else.
#[cfg(windows)]
const TEXT: &str = "PRECI_SHELL_TEXT";

/// Runs the text that is in [`TEXT`], which the programs in it don't get to see.
#[cfg(windows)]
const RUN_TEXT: &str = "preci_text=$PRECI_SHELL_TEXT; unset PRECI_SHELL_TEXT; eval \"$preci_text\"";

#[derive(Debug, PartialEq, Eq)]
enum Shell {
    /// `cmd` on Windows and `sh` elsewhere.
    System,
    /// Ends at the first line that fails.
    Strict,
    /// Bash for one line.
    Bash,
    /// `%NAME%` of `cmd` in a line that starts `bash`. Neither of the two can read all of it.
    Mixed,
}

/// What to start, and how it gets the text.
pub(crate) enum Start {
    /// The program with these arguments.
    Program(PathBuf, Vec<String>),
    /// The same, with this folder in front of its PATH.
    #[cfg(windows)]
    ProgramWith(PathBuf, Vec<String>, PathBuf),
    /// One command string for `cmd /D /S /C`, passed through without Rust's argument quoting, and a
    /// folder for the front of its PATH.
    #[cfg(windows)]
    Cmd(String, Option<PathBuf>),
    /// Bash, with the text in [`TEXT`].
    #[cfg(windows)]
    Text(PathBuf, Vec<String>, String),
    /// Git's bash, which starts a script with these arguments.
    #[cfg(windows)]
    Script(PathBuf, Vec<String>),
}

impl Start {
    pub fn program(&self) -> &Path {
        match self {
            Start::Program(program, _) => program,
            #[cfg(windows)]
            Start::ProgramWith(program, ..) => program,
            #[cfg(windows)]
            Start::Cmd(..) => Path::new("cmd"),
            #[cfg(windows)]
            Start::Text(program, ..) => program,
            #[cfg(windows)]
            Start::Script(program, _) => program,
        }
    }

    /// Call it last: it changes the PATH that the command has by then.
    pub fn apply(&self, cmd: &mut tokio::process::Command) {
        match self {
            Start::Program(_, args) => {
                cmd.args(args);
            }
            #[cfg(windows)]
            Start::ProgramWith(_, args, dir) => {
                cmd.args(args);
                first_in_path(cmd, dir);
            }
            #[cfg(windows)]
            Start::Cmd(line, dir) => {
                if let Some(dir) = dir {
                    first_in_path(cmd, dir);
                }
                // `/S` strips exactly one outer pair of quotes, so quoted programs and quoted
                // arguments inside `line` survive; `/D` skips AutoRun commands.
                cmd.arg("/D")
                    .arg("/S")
                    .arg("/C")
                    .raw_arg(format!("\"{line}\""));
            }
            #[cfg(windows)]
            Start::Text(_, args, text) => {
                cmd.args(args).env(TEXT, text);
            }
            #[cfg(windows)]
            Start::Script(_, args) => {
                cmd.args(["-c", "exec \"$0\" \"$@\""]);
                for arg in args {
                    cmd.raw_arg(in_quotes(arg));
                }
            }
        }
    }
}

/// Puts a folder in front of the PATH that the command gets.
#[cfg(windows)]
fn first_in_path(cmd: &mut tokio::process::Command, dir: &Path) {
    let set = cmd
        .as_std()
        .get_envs()
        .find(|(name, _)| name.eq_ignore_ascii_case("PATH"))
        .and_then(|(_, value)| value.map(std::ffi::OsStr::to_os_string));
    let mut path = dir.as_os_str().to_os_string();
    if let Some(old) = set.or_else(|| std::env::var_os("PATH")) {
        path.push(";");
        path.push(old);
    }
    cmd.env("PATH", path);
}

/// The folder of git's bash, for a check that names `bash` or `sh` somewhere.
#[cfg(windows)]
fn dir_of_bash<'a>(mut words: impl Iterator<Item = &'a str>) -> Option<PathBuf> {
    words
        .any(is_shell)
        .then(bash)
        .flatten()
        .and_then(|b| b.parent().map(Path::to_path_buf))
}

/// How to start the text in `run`, for a check with the variables `env`. `None`: those of preci.
pub(crate) fn start(run: &[String], env: Option<&Env>) -> io::Result<Start> {
    let text = text_of(run);
    let shell = choose(&text, cfg!(windows));
    if let Some(why) = missing(run, true) {
        return Err(io::Error::new(io::ErrorKind::NotFound, why.reason));
    }
    let bash = match shell {
        Shell::System => None,
        _ => bash_in(env),
    };
    started(text, &shell, bash)
}

/// How to start an argument list. On Windows its `bash` or `sh` is git's, like that of a text.
pub(crate) fn start_list(program: &str, args: &[String]) -> io::Result<Start> {
    let program = match names_a_shell(program) {
        true => bash().ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, no_bash().reason))?,
        false => program.into(),
    };
    // `env bash x.sh`, `cmd /c "bash x.sh"`
    #[cfg(windows)]
    if let Some(dir) = dir_of_bash(args.iter().flat_map(|a| words_of(a))) {
        return Ok(Start::ProgramWith(program, args.to_vec(), dir));
    }
    Ok(Start::Program(program, args.to_vec()))
}

/// How to start a command that somebody typed in a shell, with the program that the shell would take.
#[cfg(not(windows))]
pub(crate) fn start_as_typed(run: &[String], _dir: &Path) -> io::Result<Start> {
    Ok(Start::Program((&run[0]).into(), run[1..].to_vec()))
}

/// On Windows Rust looks in the system folders before the PATH, and only for `.exe` files. So
/// `npm`, which is `npm.cmd`, and `./gradlew`, which only a shell can start, are looked up here.
#[cfg(windows)]
pub(crate) fn start_as_typed(run: &[String], dir: &Path) -> io::Result<Start> {
    let (program, args) = (&run[0], &run[1..]);
    if is_shell(program) {
        return start_list(program, args);
    }
    let not_found = || io::Error::from(io::ErrorKind::NotFound);
    let ends = std::env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".into());
    let ends: Vec<String> = ends
        .split(';')
        .map(str::to_ascii_lowercase)
        .filter(|end| [".com", ".exe", ".bat", ".cmd"].contains(&end.as_str()))
        .collect();
    let folders = match program.contains(['/', '\\', ':']) {
        true => vec![dir.to_path_buf()],
        false => std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
            .filter(|dir| !dir.as_os_str().is_empty())
            .collect(),
    };
    let lower = program.to_ascii_lowercase();
    let complete = ends.iter().any(|end| lower.ends_with(end.as_str()));
    let names = ends.iter().map(|end| match complete {
        true => program.clone(),
        false => format!("{program}{end}"),
    });
    let names: Vec<String> = names.collect();
    let paths = folders.iter().flat_map(|f| names.iter().map(|n| f.join(n)));
    if let Some(found) = paths.into_iter().find(|p| p.is_file()) {
        return Ok(Start::Program(found, args.to_vec()));
    }
    let script = folders
        .iter()
        .map(|f| f.join(program))
        .find(|p| p.is_file());
    let script = script.ok_or_else(not_found)?;
    if !preci_core::paths::is_script(&script) {
        return Err(io::Error::other("it is neither a program nor a script"));
    }
    let bash = bash().ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, no_bash().reason))?;
    let script = script.to_string_lossy().replace('\\', "/");
    let all = [script].into_iter().chain(args.iter().cloned()).collect();
    Ok(Start::Script(bash, all))
}

/// An argument in quotes, whatever is in it. Git's bash reads one without them as a pattern for file
/// names when another program starts it.
#[cfg(windows)]
fn in_quotes(arg: &str) -> String {
    let mut out = String::from("\"");
    let mut slashes = 0;
    for c in arg.chars() {
        match c {
            '\\' => slashes += 1,
            '"' => {
                out.push_str(&"\\".repeat(slashes + 1));
                slashes = 0;
            }
            _ => slashes = 0,
        }
        out.push(c);
    }
    out.push_str(&"\\".repeat(slashes));
    out.push('"');
    out
}

fn names_a_shell(program: &str) -> bool {
    cfg!(windows) && is_shell(program)
}

/// `bash`, `SH`, `bash.exe`. A path says which one is meant, and is none.
fn is_shell(word: &str) -> bool {
    let name = word.to_ascii_lowercase();
    ["bash", "bash.exe", "sh", "sh.exe"].contains(&name.as_str())
}

/// The words of a line, without the quotes, brackets and `@` around them.
#[cfg(windows)]
fn words_of(line: &str) -> impl Iterator<Item = &str> {
    line.split(|c: char| c.is_whitespace() || "&|;<>,=".contains(c))
        .map(|w| w.trim_matches(['"', '\'', '(', ')', '@']))
}

/// The commands of a line, split at `&`, `|`, `;` and brackets that are not in quotes.
fn commands_of(line: &str) -> Vec<&str> {
    let mut quoted = false;
    line.split(|c: char| {
        quoted ^= c == '"';
        !quoted && "&|;()".contains(c)
    })
    .map(str::trim)
    .collect()
}

/// Whether a command of the line is `bash` or `sh`, or a program that starts it.
fn starts_a_shell(line: &str) -> bool {
    const STARTERS: [&str; 12] = [
        "env",
        "cross-env",
        "timeout",
        "time",
        "call",
        "start",
        "nice",
        "nohup",
        "command",
        "exec",
        "stdbuf",
        "xargs",
    ];
    commands_of(line).into_iter().any(|command| {
        let mut words = command
            .split_whitespace()
            .map(|w| w.trim_matches(['"', '\'', '@']))
            .skip_while(|w| w.is_empty() || *w == "if" || w.contains('='));
        let first = words.next().unwrap_or("").to_ascii_lowercase();
        let first = first.strip_suffix(".exe").unwrap_or(&first);
        is_shell(first) || (STARTERS.contains(&first) && words.any(is_shell))
    })
}

/// `call x`, `start x` and `@x`, which only `cmd` knows.
fn has_a_word_of_cmd(line: &str) -> bool {
    commands_of(line).iter().any(|command| {
        let first = command.split_whitespace().next().unwrap_or("");
        first.starts_with('@') || ["call", "start"].contains(&first.to_ascii_lowercase().as_str())
    })
}

/// Set when the check needs bash and there is none, or when no shell can read its line.
pub(crate) fn missing(run: &[String], shell: bool) -> Option<NotStarted> {
    if !cfg!(windows) {
        return None;
    }
    let needs = if shell {
        let text = text_of(run);
        match choose(&text, true) {
            Shell::Mixed => return Some(mixed()),
            Shell::System => starts_a_shell(&text),
            Shell::Strict | Shell::Bash => true,
        }
    } else {
        starts_a_shell(&run.join(" "))
    };
    (needs && bash().is_none()).then(no_bash)
}

fn mixed() -> NotStarted {
    NotStarted {
        program: "bash".into(),
        reason: "the line starts bash and also has a `%NAME%`, which only cmd reads".into(),
        fix: "Write `$NAME` instead of `%NAME%`, or put a text with `%` in single quotes".into(),
    }
}

fn no_bash() -> NotStarted {
    NotStarted {
        program: "bash".into(),
        reason: "this check is written for bash, and the bash that comes with Git for Windows was not found"
            .into(),
        fix: "Install Git for Windows, which has it: `winget install Git.Git`".into(),
    }
}

#[cfg(windows)]
fn started(text: String, shell: &Shell, bash: Option<PathBuf>) -> io::Result<Start> {
    let args = match shell {
        Shell::System => {
            let dir = dir_of_bash(words_of(&text));
            return Ok(Start::Cmd(text, dir));
        }
        Shell::Mixed => return Err(io::Error::new(io::ErrorKind::NotFound, mixed().reason)),
        Shell::Strict => vec!["-e", "-o", "pipefail", "-c", RUN_TEXT],
        Shell::Bash => vec!["-c", RUN_TEXT],
    };
    let bash = bash.ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, no_bash().reason))?;
    let args = args.into_iter().map(String::from).collect();
    Ok(Start::Text(bash, args, text))
}

#[cfg(not(windows))]
fn started(text: String, shell: &Shell, bash: Option<PathBuf>) -> io::Result<Start> {
    let (program, args) = match (shell, bash) {
        (Shell::Strict, Some(bash)) => (bash, vec!["-e", "-o", "pipefail", "-c"]),
        // The best that a plain `sh` can do: it has no `pipefail`.
        (Shell::Strict, None) => ("sh".into(), vec!["-e", "-c"]),
        _ => ("sh".into(), vec!["-c"]),
    };
    let mut args: Vec<String> = args.into_iter().map(String::from).collect();
    args.push(match shell {
        Shell::Strict if cfg!(target_os = "macos") => for_old_bash(&text),
        _ => text,
    });
    Ok(Start::Program(program, args))
}

/// The bash of macOS is 3.2, and before 4.1 `-e` overlooks `[[ ... ]]` and `(( ... ))`. A line that is
/// only such a condition gets ` || false`, which `-e` sees. A newer bash does the same with both.
/// In doubt a line stays as it is.
#[cfg_attr(windows, allow(dead_code))]
fn for_old_bash(text: &str) -> String {
    let mut lines = Vec::new();
    let mut quote = None;
    // The line belongs to the one before, or to a text that a program reads.
    let mut goes_on = false;
    let mut here = false;
    for line in text.split('\n') {
        let starts = quote.is_none() && !goes_on && !here;
        let mut end = line.len();
        let mut before = ' ';
        let mut chars = line.char_indices();
        while let Some((at, c)) = chars.next() {
            match (quote, c) {
                (Some('\''), '\'') | (Some('"'), '"') => quote = None,
                (Some('"') | None, '\\') => {
                    chars.next();
                }
                (None, '\'' | '"') => quote = Some(c),
                (None, '#') if before.is_whitespace() => {
                    end = at;
                    break;
                }
                _ => {}
            }
            before = c;
        }
        let (code, comment) = line.split_at(end);
        let code = code.trim_end();
        let condition = is_a_condition(code.trim_start());
        if quote.is_none() && !code.is_empty() {
            goes_on = ["\\", "&&", "|"].iter().any(|e| code.ends_with(e));
            here |= !condition && code.replace("<<<", "").contains("<<");
        }
        lines.push(match starts && quote.is_none() && condition {
            true => format!("{code} || false {comment}").trim_end().to_string(),
            false => line.to_string(),
        });
    }
    lines.join("\n")
}

/// One `[[ ... ]]` or `(( ... ))`, and nothing after it.
#[cfg_attr(windows, allow(dead_code))]
fn is_a_condition(code: &str) -> bool {
    [("[[ ", " ]]"), ("((", "))")].iter().any(|(open, close)| {
        let inner = code
            .strip_prefix(open)
            .and_then(|rest| rest.strip_suffix(close));
        inner.is_some_and(|inner| {
            let mut ends = inner.split(close).skip(1);
            !ends.any(|rest| rest.trim_start().starts_with(['&', '|', ';']))
        })
    })
}

/// The parts of `run` as one text. Lines end as a shell expects it, and the end of a YAML block
/// doesn't push what follows onto a line of its own.
fn text_of(run: &[String]) -> String {
    let parts: Vec<String> = run
        .iter()
        .map(|part| {
            part.replace("\r\n", "\n")
                .trim_end_matches('\n')
                .to_string()
        })
        .collect();
    let text = parts.join(" ");
    text.trim_matches('\n').to_string()
}

fn choose(text: &str, windows: bool) -> Shell {
    if text.lines().filter(|l| !l.trim().is_empty()).count() > 1 {
        Shell::Strict
    } else if windows && has_a_variable_of_cmd(text) && starts_a_shell(text) {
        Shell::Mixed
    } else if windows
        && !for_cmd(text)
        && !has_a_word_of_cmd(text)
        && (for_a_shell(text) || starts_a_shell(text))
    {
        Shell::Bash
    } else {
        Shell::System
    }
}

/// Whether a line has something that only `cmd` reads: `%NAME%`, `^&`, `tools\x.bat`, or a program
/// that reads the rest in a language of its own.
fn for_cmd(line: &str) -> bool {
    let escape = line
        .split('^')
        .skip(1)
        .any(|rest| rest.is_empty() || rest.starts_with(['&', '|', '<', '>', '^', '%']));
    let first = line.split_whitespace().next().unwrap_or("");
    let program = first.trim_matches('"').to_ascii_lowercase();
    let name = program.rsplit(['/', '\\']).next().unwrap_or("");
    let name = name.strip_suffix(".exe").unwrap_or(name);
    has_a_variable_of_cmd(line)
        || escape
        || program.contains('\\')
        || line.starts_with("if exist ")
        || line.starts_with("if not exist ")
        || ["cmd", "powershell", "pwsh"].contains(&name)
}

/// `%NAME%`. `X=1 '%PATH%'` is no `cmd`, which has no `'`.
fn has_a_variable_of_cmd(line: &str) -> bool {
    let mut between = line.split('%').skip(1);
    let last = line.matches('%').count().saturating_sub(1);
    let variable = between.by_ref().take(last).any(|n| {
        !n.is_empty()
            && n.chars()
                .all(|c| c.is_ascii_alphanumeric() || "_()".contains(c))
    });
    variable && !line.contains('\'')
}

/// Whether a line has something that `cmd` doesn't know and a shell does.
fn for_a_shell(line: &str) -> bool {
    const WORDS: [&str; 17] = [
        "test", "[", "[[", "export", "source", ".", "!", "{", "true", "false", "while", "until",
        "case", "unset", "eval", "local", "readonly",
    ];
    if line.contains('`') || line.contains("/dev/null") {
        return true;
    }
    let mut commands = vec![String::new()];
    let mut quoted = false;
    let mut before = ' ';
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        let next = chars.peek().copied().unwrap_or(' ');
        match c {
            '"' => quoted = !quoted,
            // A variable, also in quotes, or `$(...)`.
            '$' if next.is_ascii_alphanumeric() || "_{(?@#*!'".contains(next) => return true,
            _ if quoted => {}
            // `'a b'`, but not `it's`.
            '\'' if (before.is_whitespace() || "=(".contains(before))
                && chars.clone().any(|c| c == '\'') =>
            {
                return true;
            }
            // `cmd` gives the rest of the line to the first program.
            ';' if next.is_whitespace() => return true,
            '#' if before.is_whitespace() => return true,
            '&' | '|' | '(' => {
                commands.push(String::new());
                before = c;
                continue;
            }
            _ => {}
        }
        commands.last_mut().expect("never empty").push(c);
        before = c;
    }
    commands.iter().any(|command| {
        let mut words = command.split_whitespace().peekable();
        words.next_if_eq(&"if");
        let first = words.next().unwrap_or("");
        let sets = first.split_once('=').is_some_and(|(name, _)| {
            !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        });
        sets || WORDS.contains(&first) || first.starts_with("./") || first.starts_with("../")
    })
}

/// The bash that belongs to the installed git. Never the one in `System32`, which is WSL: another
/// computer with other files. `bin\bash.exe` also puts `sed`, `grep` and the like on the PATH.
#[cfg(windows)]
fn bash() -> Option<PathBuf> {
    static BASH: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();
    BASH.get_or_init(|| preci_core::git::program_of_git("bin/bash.exe"))
        .clone()
}

/// Git's bash is the same one for every check.
#[cfg(windows)]
fn bash_in(_: Option<&Env>) -> Option<PathBuf> {
    bash()
}

#[cfg(not(windows))]
fn bash() -> Option<PathBuf> {
    bash_in(None)
}

#[cfg(not(windows))]
fn bash_in(env: Option<&Env>) -> Option<PathBuf> {
    let path = match env {
        Some(env) => env.get(std::ffi::OsStr::new("PATH")).cloned(),
        None => std::env::var_os("PATH"),
    }?;
    std::env::split_paths(&path)
        .map(|dir| dir.join("bash"))
        .find(|p| p.is_file())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn windows(text: &str) -> Shell {
        choose(&text_of(&[text.to_string()]), true)
    }

    #[test]
    fn several_lines_are_strict_everywhere() {
        for text in ["a\nb", "a\r\nb\r\n", "# note\na", "a\n\n\nb"] {
            assert_eq!(windows(text), Shell::Strict, "{text:?}");
            assert_eq!(choose(text, false), Shell::Strict, "{text:?}");
        }
        for text in ["npm test", "npm test\n", "\n\nnpm test\r\n"] {
            assert_eq!(windows(text), Shell::System, "{text:?}");
            assert_eq!(choose(text, false), Shell::System, "{text:?}");
        }
    }

    #[test]
    fn a_line_for_cmd_stays_there() {
        for text in [
            "npm run build && npm test",
            "\"C:\\Program Files\\x\\y.exe\" --a \"b c\"",
            "tools\\check.bat $x",
            "echo %PATH%",
            "echo it's",
            "echo don't and won't",
            "echo a ^& b",
            "if exist x (del x) else (echo 'x')",
            "powershell -Command \"$x = 1; exit $x\"",
            "cmd /c \"echo $x\"",
            "findstr \"^x$\" file",
            "set PATH=a;b&& npm test",
            "git diff HEAD^ --stat",
            "npm test 2>nul",
        ] {
            assert_eq!(windows(text), Shell::System, "{text}");
        }
    }

    #[test]
    fn a_line_for_a_shell_runs_in_bash() {
        for text in [
            "echo $HOME",
            "echo \"${HOME}\"",
            "x=$(pwd)",
            "pytest -k 'a and b'",
            "grep '^x' file",
            "date '+%Y%m%d'",
            "[ -f x ]",
            "a && [ -f x ]",
            "if test -f x; then a; fi",
            "npm test || true",
            "export A=1",
            "CI=1 npm test",
            "./gradlew test",
            "npm ci; npm test",
            "npm test 2>/dev/null",
            "npm test # all of them",
            "bash scripts/test.sh",
            "npm ci && sh test.sh",
            "bash.exe x.sh",
            "\"bash\" x.sh",
            "BASH x.sh",
            "env A=1 bash x.sh",
            "timeout 60 bash x.sh",
            "bash x.sh '%Y%m%d'",
        ] {
            assert_eq!(windows(text), Shell::Bash, "{text}");
        }
    }

    #[test]
    fn a_line_for_both_is_an_error() {
        for text in ["bash x.sh %OS%", "npm ci && env bash x.sh %A%"] {
            assert_eq!(windows(text), Shell::Mixed, "{text}");
            assert_ne!(choose(text, false), Shell::Mixed, "{text}");
        }
        // Here `cmd` reads the line, and finds git's bash.
        for text in [
            "call bash x.sh",
            "@bash x.sh",
            "echo %OS% sh",
            "start /wait bash x.sh",
        ] {
            assert_eq!(windows(text), Shell::System, "{text}");
        }
        assert!(mixed().fix.contains("$NAME"));
    }

    #[test]
    fn an_old_bash_stops_at_a_condition() {
        for (text, wanted) in [
            ("a\n[[ x == y ]]\nb", "a\n[[ x == y ]] || false\nb"),
            ("a\n  (( n > 1 ))  # why", "a\n  (( n > 1 )) || false # why"),
            (
                "a\n(( 1 << n ))\n((n))",
                "a\n(( 1 << n )) || false\n((n)) || false",
            ),
            (
                "a\n[[ $x =~ [[:digit:]] ]]",
                "a\n[[ $x =~ [[:digit:]] ]] || false",
            ),
            (
                "a # it's\n[[ $# == 1 ]]",
                "a # it's\n[[ $# == 1 ]] || false",
            ),
        ] {
            assert_eq!(for_old_bash(text), wanted);
        }
        for text in [
            // The shell itself doesn't stop here.
            "a\n[[ x ]] && [[ y ]]",
            "a\n(( 0 )) || (( 1 ))",
            "a &&\n[[ x ]]",
            "a || # or\n\n[[ x ]]",
            "a \\\n[[ x ]]",
            "if [[ x ]]; then\nb\nfi",
            // Text, no command.
            "cat <<E\n[[ x ]]\nE",
            "echo 'a\n[[ x ]]\nb'",
            "echo \"a \\\"\n(( 0 ))\n\"",
        ] {
            assert_eq!(for_old_bash(text), text);
        }
    }

    #[test]
    fn parts_that_follow_a_text_stay_on_its_last_line() {
        let run = ["a\nb\n".to_string(), "--flag".to_string()];
        assert_eq!(text_of(&run), "a\nb --flag");
    }

    #[cfg(windows)]
    #[test]
    fn without_bash_nothing_starts() {
        let run = |shell| started("a\nb".into(), &shell, None).err().map(|e| e.kind());
        assert_eq!(run(Shell::Strict), Some(io::ErrorKind::NotFound));
        assert_eq!(run(Shell::Bash), Some(io::ErrorKind::NotFound));
        assert!(no_bash().fix.contains("winget install Git.Git"));
    }

    #[cfg(windows)]
    #[test]
    fn a_list_gets_the_same_bash() {
        for name in ["bash", "sh", "Bash.exe"] {
            let start = start_list(name, &["x.sh".into()]).unwrap();
            assert_eq!(Some(start.program().to_path_buf()), bash(), "{name}");
        }
        // A path says which one is meant.
        for name in ["bin/bash", "C:/x/sh.exe", "npm"] {
            let start = start_list(name, &[]).unwrap();
            assert_eq!(start.program(), Path::new(name));
        }
    }

    #[cfg(windows)]
    #[test]
    fn the_bash_is_that_of_git() {
        let bash = bash().unwrap();
        assert!(bash.ends_with("bin/bash.exe") && bash.is_file());
        assert!(!bash.to_string_lossy().to_lowercase().contains("system32"));
    }
}
