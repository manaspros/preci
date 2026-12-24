//! One command that somebody typed in a terminal: is it a build, a test or a lint that preci knows?
//!
//! The rule is the one for the steps of a workflow ([`crate::verdict`]), and stricter: a workflow
//! ends its steps, but a person also starts dev servers and watchers. And here a command that only
//! looks, such as `ls tests`, is no check.

use std::path::Path;

use preci_core::config::{CheckDef, CheckKind};

use crate::shell::{self, Command};
use crate::verdict;
use crate::{infer_kind, make_def, package};

/// The shell that reads a command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Syntax {
    Posix,
    PowerShell,
}

/// A command as a check that is in no file, to be run where `dir` says.
pub fn definition(words: Vec<String>, dir: &Path, kind: Option<CheckKind>) -> CheckDef {
    let mut def = make_def(words, false, kind.unwrap_or(CheckKind::Other));
    def.cwd = Some(dir.to_path_buf());
    def
}

/// What the command is, if it is known to be a check or a build that ends and that may run twice.
/// `dir` is the folder it starts in, and `root` that of the repo around it.
pub fn known(root: &Path, dir: &Path, words: &[String]) -> Option<CheckKind> {
    let place = dir.strip_prefix(root).ok()?.to_str()?.replace('\\', "/");
    let all: Vec<&str> = words.iter().map(String::as_str).collect();
    if verdict::without_keywords(&all).len() != all.len() || verdict::endless(&all) {
        return None;
    }
    let command = Command {
        words: words.to_vec(),
        ..Command::default()
    };
    verdict::may_run(&command, &place).then_some(())?;
    let kind = infer_kind(&words.join(" "));
    if !verdict::works_on_the_project(&all, kind) || !package::ends(root, &place, &all) {
        return None;
    }
    Some(kind)
}

/// Whether the command is known to go on until somebody stops it: a dev server, a watcher.
pub fn is_endless(root: &Path, dir: &Path, words: &[String]) -> bool {
    let all: Vec<&str> = words.iter().map(String::as_str).collect();
    let place = dir.strip_prefix(root).ok().and_then(Path::to_str);
    verdict::endless(&all)
        || place.is_some_and(|dir| package::is_server(root, &dir.replace('\\', "/"), &all))
}

/// The words of `text`, if it is one plain command that means the same behind `preci --`. `None`
/// for anything that a shell does more with than split it at the spaces: a pipe, a variable, a
/// pattern for file names.
pub fn one_command(text: &str, syntax: Syntax) -> Option<Vec<String>> {
    let text = text.trim();
    let mut quote = None;
    let mut start = true;
    for c in text.chars() {
        let plain = c.is_ascii_alphanumeric() || " \t-_./:=,+@%".contains(c);
        let fine = match (quote, c) {
            (_, '\n' | '\r' | '\0') => false,
            (Some(q), c) if c == q => {
                quote = None;
                true
            }
            (Some('\''), _) => true,
            (Some(_), _) => !"$`\\!".contains(c),
            (None, '\'' | '"') => {
                quote = Some(c);
                true
            }
            // `@name` and `a,b` are something else in PowerShell.
            (None, '@') if syntax == Syntax::PowerShell => false,
            (None, ',') if syntax == Syntax::PowerShell => false,
            (None, _) => plain && !(start && c == '%'),
        };
        // It passes a quote inside of an argument on in a way of its own.
        let odd = syntax == Syntax::PowerShell
            && matches!((quote, c), (Some('\''), '"') | (Some('"'), '\''));
        if !fine || odd {
            return None;
        }
        start = quote.is_none() && c.is_whitespace();
    }
    let mut commands = shell::commands(text)?;
    let command = commands.pop().filter(|_| commands.is_empty())?;
    let whole = command.scope == 0 && command.writes.is_empty();
    // `--%` turns off how PowerShell reads the rest.
    let first = command.words.first()?;
    let plain = !first.is_empty()
        && !first.contains(['=', '%', ' '])
        && !first.starts_with('-')
        && !command.words.iter().any(|w| w == "--%");
    (whole && plain).then_some(command.words)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_command_is_only_what_a_shell_just_splits() {
        let posix = |text| one_command(text, Syntax::Posix);
        assert_eq!(posix("npm test").unwrap(), ["npm", "test"]);
        assert_eq!(
            posix("pytest -k 'a and $b' \"x y\"").unwrap(),
            ["pytest", "-k", "a and $b", "x y"]
        );
        for text in [
            "", "a; b", "a &", "a | b", "a > b", "a < b", "a 2>&1", "(a)", "a $B", "a \"$B\"",
            "a `b`", "a *.rs", "a {b,c}", "a ~/x", "a\nb", "A=1 b", "a # b", "a \\\n b", "a 'b",
            "! a",
        ] {
            assert_eq!(posix(text), None, "{text:?}");
        }
        for text in ["a @b", "a x,y", "a --% b", "a 'say \"x\"'", "a $b", "& a"] {
            assert_eq!(one_command(text, Syntax::PowerShell), None, "{text:?}");
        }
    }

    #[test]
    fn knows_servers_and_watchers() {
        let dir = tempfile::tempdir().unwrap();
        let scripts = r#"{"scripts": {"dev": "node x.js", "site": "vite", "up": "npm run site",
            "test": "vitest run", "odd": "a $(b"}}"#;
        std::fs::write(dir.path().join("package.json"), scripts).unwrap();
        let endless = |text: &str| {
            let words: Vec<String> = text.split(' ').map(String::from).collect();
            is_endless(dir.path(), dir.path(), &words)
        };
        for text in [
            "npm run dev",
            "npm start",
            "npm run site",
            "npm run up",
            "npx vite",
            "nodemon x.js",
            "npx vitest --watch",
            "npx vitest watch",
            "webpack serve",
            "next dev",
        ] {
            assert!(endless(text), "{text}");
        }
        for text in [
            "npm test",
            "npm run odd",
            "npm run none",
            "node server.js",
            "cargo test",
            "make",
            "pytest server",
            "eslint server src",
            "npx eslint server",
            "npx vitest server",
            "ls server",
        ] {
            assert!(!endless(text), "{text}");
        }
    }

    #[test]
    fn knows_what_builds_tests_or_lints_and_ends() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let scripts = r#"{"scripts": {
            "test": "vitest run", "lint": "eslint .", "build": "vite build", "test:watch": "vitest --watch",
            "test:all": "npm run test:watch", "check": "tsc -w", "typecheck": "tsc --noEmit",
            "test:fix": "eslint --fix .", "test:serve": "webpack serve", "e2e": "run-p test lint",
            "build:dev": "webpack --watch=false" }}"#;
        std::fs::write(root.join("package.json"), scripts).unwrap();
        std::fs::create_dir_all(root.join("web")).unwrap();
        let known = |text: &str| {
            let words: Vec<String> = text.split(' ').map(String::from).collect();
            known(root, root, &words)
        };
        for text in [
            "npm test",
            "npm run lint",
            "npm run build",
            "npm run typecheck",
            "npm run build:dev",
            "npx vitest run",
            "npx tsc --noEmit",
            "yarn eslint src",
            "cargo test --workspace",
            "cargo build --release",
            "cargo check",
            "cargo clippy --all-targets",
            "cargo nextest run",
            "go test ./...",
            "go build ./...",
            "go vet ./...",
            "pytest -q tests",
            "pytest server",
            "eslint server src",
            "python -m pytest",
            "make test",
            "mvn verify",
            "dotnet build",
        ] {
            assert!(known(text).is_some(), "{text}");
        }
        for text in [
            "npm run test:watch",
            "npm run test:all",
            "npm run test:fix",
            "npm run test:serve",
            "npm run check",
            "npm run e2e",
            "npm run nothing",
            "npm run dev",
            "npm start",
            "npm ci",
            "npm install",
            "npm ls test",
            "npm test -w web",
            "npx vitest --watch",
            "npx tsc -w",
            "cargo run",
            "cargo watch -x test",
            "cargo tree -p tests",
            "cargo test --help",
            "cargo publish",
            "git diff tests",
            "git push",
            "ls tests",
            "cat build",
            "mkdir build",
            "diff test build",
            "make deploy",
            "time npm test",
            "terraform apply",
            "rm -rf build",
            "python script.py",
        ] {
            assert_eq!(known(text), None, "{text}");
        }
    }
}
