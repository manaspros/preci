//! One command that somebody typed in a terminal: is it a build, a test or a lint that preci knows?
//!
//! The person or the rules of Claude Code let it run, so nothing here is about that. A command that is
//! known as a check gets the protection of one ([`known`]). Whether it may also start a second time
//! after it ran out of memory is a harder question, because a deploy must never do that. So there
//! only what preci runs unasked itself counts ([`crate::known`]), or a plain build ([`may_repeat`]).

use std::path::Path;

use preci_core::config::{CheckDef, CheckKind};
use serde_json::Value;

use crate::verdict::listed;
use crate::{Why, database, files, infer_kind, known, make_def, shell, shows, text_of, verdict};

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

/// What the command is, if it is known to be a check or a build that ends, and nothing in it is known
/// to do harm. `dir` is the folder it starts in, and `root` that of the repo around it.
pub fn known(root: &Path, dir: &Path, words: &[String]) -> Option<CheckKind> {
    let place = dir.strip_prefix(root).ok()?.to_str()?.replace('\\', "/");
    let all: Vec<&str> = words.iter().map(String::as_str).collect();
    if verdict::without_keywords(&all).len() != all.len() || verdict::endless(&all) {
        return None;
    }
    let text = words.join(" ");
    let kind = infer_kind(&text);
    if !verdict::works_on_the_project(&all, kind) {
        return None;
    }
    shows::forget();
    // Tests of the whole app and those with a database are heavy too, so they get the protection.
    const FINE: &[Why] = &[Why::Services, Why::Database, Why::EndToEnd];
    let judged = verdict::judge(&text, Some(&place)).err();
    let mut reasons = judged
        .into_iter()
        .chain(shows::on_github(root, Some(&place), &text, &[]));
    let harm = reasons.any(|reason| !FINE.contains(&reason.why));
    let manager = all.iter().any(|w| listed(MANAGERS, verdict::tool_name(w)));
    let ends = !manager || serves(root, &place, &all) == Some(false);
    (!harm && ends).then_some(kind)
}

/// Whether the command may start a second time after it ran out of memory. It is a check that preci
/// runs unasked itself, or a plain build. For everything else nobody has read what it does.
pub fn may_repeat(root: &Path, dir: &Path, words: &[String]) -> bool {
    let place = dir.strip_prefix(root).ok().and_then(Path::to_str);
    let Some(place) = place.map(|p| p.replace('\\', "/")) else {
        return false;
    };
    let all: Vec<&str> = words.iter().map(String::as_str).collect();
    let kind = infer_kind(&words.join(" "));
    if verdict::endless(&all) || !verdict::works_on_the_project(&all, kind) {
        return false;
    }
    shows::forget();
    let may = known::again(root, &place, &all)
        .is_some_and(|calls| !database::may_test(&calls) || database::evidence(root).is_none());
    may && files::all_read()
}

/// Whether the command is known to go on until somebody stops it: a dev server, a watcher.
pub fn is_endless(root: &Path, dir: &Path, words: &[String]) -> bool {
    let all: Vec<&str> = words.iter().map(String::as_str).collect();
    let place = dir.strip_prefix(root).ok().and_then(Path::to_str);
    verdict::endless(&all)
        || place.is_some_and(|dir| serves(root, &dir.replace('\\', "/"), &all) == Some(true))
}

const MANAGERS: &str = "npm pnpm yarn bun";

/// Whether a script of a `package.json` is a server or a watcher, by its name or by what it starts.
/// `None` when there is no such script, or when a part of it can't be read.
fn serves(root: &Path, dir: &str, words: &[&str]) -> Option<bool> {
    let (folder, script) = script_of(dir, words)?;
    if verdict::endless(&["x", &script]) {
        return Some(true);
    }
    let text = text_of(root, &known::file_in(&folder, "package.json"))?;
    let package: Value = serde_json::from_str(&text).ok()?;
    let text = |name: &str| package.get("scripts")?.get(name)?.as_str();
    if text(&script).is_none() {
        // `yarn eslint` is the program itself.
        return verdict::works_on_the_project(&[&script], CheckKind::Other).then_some(false);
    }
    let mut next = vec![script];
    let mut seen: Vec<String> = vec![];
    let mut unread = false;
    while let Some(script) = next.pop() {
        if verdict::endless(&["x", &script]) {
            return Some(true);
        }
        if seen.contains(&script) {
            continue;
        }
        let around = [
            format!("pre{script}"),
            script.clone(),
            format!("post{script}"),
        ];
        for text in around.iter().filter_map(|name| text(name)) {
            let commands = shell::commands(text);
            unread |= commands.is_none();
            for command in commands.unwrap_or_default() {
                let words: Vec<&str> = command.words.iter().map(String::as_str).collect();
                if verdict::endless(&words) {
                    return Some(true);
                }
                let inner = script_of("", verdict::without_keywords(&words));
                next.extend(inner.filter(|(to, _)| to.is_empty()).map(|(_, name)| name));
            }
        }
        seen.push(script);
    }
    (!unread).then_some(false)
}

/// The script that `npm run x`, `yarn x` or `pnpm --dir web x` starts, and its folder.
fn script_of(dir: &str, words: &[&str]) -> Option<(String, String)> {
    let at = |w: &&str| listed(MANAGERS, verdict::tool_name(w));
    let start = words.iter().position(at)?;
    // Scripts of other packages, which nobody reads here. They can be named behind the script too.
    const OTHERS: &str = "--filter -F --workspace -w --workspaces -ws -r --recursive";
    let own = words[start..].iter().take_while(|w| **w != "--");
    if own
        .into_iter()
        .any(|w| listed(OTHERS, w.split('=').next().unwrap_or(w)))
    {
        return None;
    }
    let mut folder = dir.to_string();
    let mut run = false;
    let mut args = words[start + 1..].iter();
    while let Some(arg) = args.next() {
        let (option, value) = match arg.split_once('=') {
            Some((option, value)) => (option, Some(value)),
            None => (*arg, None),
        };
        match option {
            "--prefix" | "-C" | "--dir" | "--cwd" => {
                folder = known::enter(&folder, value.or_else(|| args.next().copied())?)?;
            }
            _ if arg.starts_with('-') => {}
            "run" | "run-script" if !run => run = true,
            _ if run || *arg == "test" => return Some((folder, arg.to_string())),
            _ if verdict::tool_name(words[start]) == "npm" || verdict::is_own_command(arg) => {
                return None;
            }
            _ => return Some((folder, arg.to_string())),
        }
    }
    None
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
    #[test]
    fn only_what_is_known_to_the_end_starts_a_second_time() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let scripts = r#"{"scripts": {
            "test": "vitest run", "lint": "eslint .", "build": "vite build", "test:watch": "vitest --watch",
            "test:all": "npm run test:watch", "check": "tsc -w", "typecheck": "tsc --noEmit",
            "test:fix": "eslint --fix .", "test:serve": "webpack serve", "e2e": "run-p test lint",
            "build:dev": "webpack --watch=false" }}"#;
        std::fs::write(root.join("package.json"), scripts).unwrap();
        let tools = ["eslint", "typescript", "vite", "vitest", "webpack"];
        let locked = tools.map(|t| format!("\"node_modules/{t}\": {{\"version\": \"1.0.0\"}}"));
        let lock = format!("{{\"packages\": {{{}}}}}", locked.join(", "));
        std::fs::write(root.join("package-lock.json"), lock).unwrap();
        std::fs::create_dir_all(root.join("web")).unwrap();
        let again = |text: &str| {
            let words: Vec<String> = text.split(' ').map(String::from).collect();
            may_repeat(root, root, &words)
        };
        for text in [
            "npm test",
            "npm run lint",
            "npm run build",
            "npm run typecheck",
            "npm run build:dev",
            "npx vitest run",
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
            "dotnet build",
        ] {
            assert!(again(text), "{text}");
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
            // Nobody has read what these run. It could be a deploy.
            "make test",
            "mvn verify",
            "npm run build -- --outDir=../x",
            // The package of this name is another one, and npx may get it.
            "npx tsc --noEmit",
            "time npm test",
            "terraform apply",
            "rm -rf build",
            "python script.py",
        ] {
            assert!(!again(text), "{text}");
        }
    }
    #[test]
    fn tests_that_may_use_a_database_get_no_second_try() {
        let dir = tempfile::tempdir().unwrap();
        let again = |text: &str| {
            let words: Vec<String> = text.split(' ').map(String::from).collect();
            may_repeat(dir.path(), dir.path(), &words)
        };
        assert!(again("cargo test"));
        let driver = "[dependencies]\ntokio-postgres = \"0.7\"\n";
        std::fs::write(dir.path().join("Cargo.toml"), driver).unwrap();
        assert!(!again("cargo test"));
        assert!(again("cargo clippy"));
    }
}
