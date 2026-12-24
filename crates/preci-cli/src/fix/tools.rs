//! Which command repairs what a check complains about: the check's own `fix`, or one made from its
//! `run` for tools that preci knows.

use std::path::Path;
use std::sync::LazyLock;

use preci_core::config::{CheckDef, CheckKind, Where};
use regex::Regex;

use crate::prep::{cwd_of, script_of, tool_stem};

/// The repair of `def`, ready to run in its place: same folder, environment and time limit.
pub(crate) fn fix_of(root: &Path, def: &CheckDef) -> Option<CheckDef> {
    if matches!(def.kind, CheckKind::Test | CheckKind::Eval) || def.r#where == Where::Remote {
        return None;
    }
    let (run, shell) = match &def.fix {
        Some(run) => (run.clone(), def.shell),
        None => (found(&cwd_of(root, def), def)?, false),
    };
    Some(CheckDef {
        run,
        shell,
        depends_on: Vec::new(),
        report: None,
        parser: None,
        rerun_failed: 0,
        when: None,
        fix: None,
        ..def.clone()
    })
}

fn found(cwd: &Path, def: &CheckDef) -> Option<Vec<String>> {
    if let (true, [text]) = (def.shell, def.run.as_slice())
        && let Some(run) = gofmt_test(text)
    {
        return Some(run);
    }
    let Plain { launcher, words } = plain(cwd, def)?;
    Some(launcher.into_iter().chain(repair(&words)?).collect())
}

/// A command that calls one tool and nothing else.
pub(crate) struct Plain {
    /// What starts `words` when they stood in a package.json script, else empty.
    pub launcher: Vec<String>,
    pub words: Vec<String>,
}

/// What `def` runs, looked up in package.json and without a shell. `None` when it is more than one
/// call of a tool.
pub(crate) fn plain(cwd: &Path, def: &CheckDef) -> Option<Plain> {
    let (launcher, words): (&[&str], _) = if def.shell {
        let [text] = def.run.as_slice() else {
            return None;
        };
        (&[], plain_words(text)?)
    } else if let Some(script) = script_of(cwd, &def.run) {
        let after = script.after.iter().filter(|a| *a != "--").cloned();
        let words: Vec<String> = script.tokens.iter().cloned().chain(after).collect();
        // Outside a script the tool isn't on the PATH. None of these installs anything.
        let launcher: &[&str] = match (tool_position(&words)?, script.manager) {
            (1.., _) => &[],
            (0, "npm") => &["npm", "exec", "--no", "--"],
            (0, "pnpm") => &["pnpm", "exec"],
            (0, "yarn") => &["yarn", "run"],
            (0, _) => &["bun", "run"],
        };
        (launcher, words)
    } else {
        (&[], def.run.clone())
    };
    Some(Plain {
        launcher: launcher.iter().map(|s| (*s).to_string()).collect(),
        words,
    })
}

/// `test -z "$(gofmt -l .)"`, the usual way to make gofmt fail.
fn gofmt_test(text: &str) -> Option<Vec<String>> {
    static FORM: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"^\s*(?:test|\[)\s+-z\s+"?\$\(gofmt((?:\s+[\w./-]+)+)\s*\)"?(?:\s*\])?\s*$"#)
            .expect("valid regex")
    });
    let args = FORM.captures(text)?.get(1)?.as_str().split_whitespace();
    let whole: Vec<String> = std::iter::once("gofmt")
        .chain(args)
        .map(String::from)
        .collect();
    repair(&whole)
}

/// A shell command that needs no shell.
fn plain_words(text: &str) -> Option<Vec<String>> {
    if text.contains(|c: char| "&|;<>$`()\"'\\*?[]{}~#\n".contains(c)) {
        return None;
    }
    let words: Vec<String> = text.split_whitespace().map(String::from).collect();
    (!words.first()?.contains('=')).then_some(words)
}

/// Where the tool is in `argv`, behind a program that only starts it.
fn tool_position(argv: &[String]) -> Option<usize> {
    let word = |i: usize| argv.get(i).map(String::as_str);
    let after_flags = |from: usize, known: &[&str]| {
        let skip = argv
            .get(from..)?
            .iter()
            .take_while(|a| known.contains(&a.as_str()));
        Some(from + skip.count())
    };
    let at = match (tool_stem(word(0)?), word(1)) {
        ("npx" | "bunx", _) => after_flags(1, &["--no", "--no-install", "-y", "--yes", "--"])?,
        ("npm", Some("exec")) => after_flags(2, &["--no", "--yes", "-y", "--"])?,
        ("pnpm" | "yarn", Some("exec")) => 2,
        ("yarn", Some(_)) => 1,
        ("uv", Some("run")) => after_flags(2, &["--frozen", "--locked", "--no-sync", "-q"])?,
        ("uvx", _) => 1,
        ("poetry" | "pipenv" | "pdm" | "rye", Some("run")) => 2,
        ("python" | "python3" | "py", Some("-m")) => 2,
        _ => 0,
    };
    (at < argv.len()).then_some(at)
}

/// `argv` turned from looking into repairing.
fn repair(argv: &[String]) -> Option<Vec<String>> {
    let at = tool_position(argv)?;
    let (start, rest) = argv.split_at(at + 1);
    let args = repaired(tool_stem(&argv[at]), rest)?;
    Some(start.iter().cloned().chain(args).collect())
}

/// The arguments with which `tool` repairs, given those with which it looks.
fn repaired(tool: &str, args: &[String]) -> Option<Vec<String>> {
    let has = |any: &[&str]| args.iter().any(|a| any.contains(&a.as_str()));
    let without = |drop: &[&str]| -> Vec<String> {
        let keep = args.iter().filter(|a| !drop.contains(&a.as_str()));
        keep.cloned().collect()
    };
    // `extra` behind the first `n` arguments.
    let with = |mut list: Vec<String>, n: usize, extra: &[&str]| {
        list.splice(n..n, extra.iter().map(|s| (*s).to_string()));
        list
    };
    let first = args.first().map(String::as_str);
    match tool {
        "prettier" => {
            const LOOK: [&str; 4] = ["--check", "-c", "--list-different", "-l"];
            (has(&LOOK) && !has(&["--write", "-w"])).then(|| with(without(&LOOK), 0, &["--write"]))
        }
        "eslint" => {
            let fixes = args.iter().any(|a| a.starts_with("--fix")) || has(&["--stdin"]);
            (!fixes).then(|| with(args.to_vec(), 0, &["--fix"]))
        }
        "ruff" => match first? {
            "check" if !has(&["--fix", "--fix-only"]) => {
                Some(with(without(&["--diff", "--no-fix"]), 1, &["--fix"]))
            }
            "format" if has(&["--check", "--diff"]) => Some(without(&["--check", "--diff"])),
            _ => None,
        },
        "black" => has(&["--check", "--diff"]).then(|| without(&["--check", "--diff"])),
        "gofmt" => {
            (has(&["-l", "-d"]) && !has(&["-w"])).then(|| with(without(&["-l", "-d"]), 0, &["-w"]))
        }
        "biome" => match first? {
            _ if has(&["--write", "--fix", "--apply"]) => None,
            "check" | "lint" | "format" => Some(with(args.to_vec(), 1, &["--write"])),
            "ci" => {
                let mut list = args.to_vec();
                list[0] = "check".into();
                Some(with(list, 1, &["--write"]))
            }
            _ => None,
        },
        "cargo" => {
            let n = usize::from(first?.starts_with('+'));
            match args.get(n).map(String::as_str)? {
                "fmt" if has(&["--check"]) => {
                    let mut list = without(&["--check"]);
                    if list.last().is_some_and(|a| a == "--") {
                        list.pop();
                    }
                    Some(list)
                }
                // The state of the work is saved, which is what these two would insist on.
                "clippy" if !has(&["--fix"]) => Some(with(
                    args.to_vec(),
                    n + 1,
                    &["--fix", "--allow-dirty", "--allow-staged"],
                )),
                _ => None,
            }
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use preci_core::config::parse_config;

    fn fix(root: &Path, yaml: &str) -> Option<String> {
        let config = parse_config(&format!("checks: {{c: {{{yaml}}}}}")).unwrap();
        fix_of(root, &config.checks["c"]).map(|def| def.run.join(" "))
    }

    fn of(command: &str) -> Option<String> {
        let list = command.split(' ').map(|w| format!("'{w}'"));
        let list = list.collect::<Vec<_>>().join(", ");
        fix(Path::new("."), &format!("run: [{list}]"))
    }

    #[test]
    fn known_tools_are_turned_from_looking_to_repairing() {
        for (run, want) in [
            ("prettier --check .", "prettier --write ."),
            ("npx prettier -l src", "npx prettier --write src"),
            (
                "eslint . --max-warnings 0",
                "eslint --fix . --max-warnings 0",
            ),
            ("ruff check .", "ruff check --fix ."),
            ("ruff format --check --diff .", "ruff format ."),
            (
                "uv run --frozen ruff check",
                "uv run --frozen ruff check --fix",
            ),
            ("python -m black --check src", "python -m black src"),
            ("gofmt -l -s .", "gofmt -w -s ."),
            ("cargo fmt --all -- --check", "cargo fmt --all"),
            ("cargo fmt --check", "cargo fmt"),
            (
                "cargo clippy --all-targets -- -D warnings",
                "cargo clippy --fix --allow-dirty --allow-staged --all-targets -- -D warnings",
            ),
            ("biome ci src", "biome check --write src"),
            (
                "npx @biomejs/biome lint .",
                "npx @biomejs/biome lint --write .",
            ),
        ] {
            assert_eq!(of(run).as_deref(), Some(want), "{run}");
        }
    }

    #[test]
    fn what_preci_does_not_know_has_no_fix() {
        for run in [
            "make lint",
            "tsc --noEmit",
            "prettier --write .",
            "eslint --fix .",
            "ruff format .",
            "gofmt -w .",
            "cargo test",
            "uv run --with ruff pytest",
            "npx",
            "npm run lint",
        ] {
            assert_eq!(of(run), None, "{run}");
        }
        let root = Path::new(".");
        assert_eq!(fix(root, "run: [eslint, .], kind: test"), None);
        assert_eq!(fix(root, "run: [eslint, .], where: remote"), None);
    }

    #[test]
    fn the_config_decides_before_preci_does() {
        let root = Path::new(".");
        assert_eq!(
            fix(root, "run: [eslint, .], fix: [npm, run, tidy]").as_deref(),
            Some("npm run tidy")
        );
        let shell = "run: 'a | b', shell: true, fix: 'c | d'";
        assert_eq!(fix(root, shell).as_deref(), Some("c | d"));
    }

    #[test]
    fn simple_shell_commands_are_understood() {
        let root = Path::new(".");
        for (run, want) in [
            (r#"test -z "$(gofmt -l .)""#, Some("gofmt -w .")),
            ("[ -z $(gofmt -s -l cmd pkg) ]", Some("gofmt -w -s cmd pkg")),
            ("black --check .", Some("black .")),
            ("black --check . && pytest", None),
        ] {
            assert_eq!(
                fix(root, &format!("run: '{run}', shell: true")).as_deref(),
                want,
                "{run}"
            );
        }
    }

    #[test]
    fn a_package_script_runs_through_its_manager() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("package.json"),
            r#"{"scripts": {"lint": "eslint src", "all": "eslint . && tsc"}}"#,
        )
        .unwrap();
        let of = |yaml: &str| fix(dir.path(), yaml);
        assert_eq!(
            of("run: [npm, run, lint, --, --quiet]").as_deref(),
            Some("npm exec --no -- eslint --fix src --quiet")
        );
        assert_eq!(
            of("run: [pnpm, run, lint]").as_deref(),
            Some("pnpm exec eslint --fix src")
        );
        assert_eq!(of("run: [npm, run, all]"), None);
    }
}
