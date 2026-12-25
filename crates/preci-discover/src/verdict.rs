//! Whether a workflow's step may run on a person's own computer.
//!
//! Workflow steps are written for a machine that is thrown away. So a step runs here only if
//! *every* command in it is known to be a check, or known to do no harm. Everything else is listed
//! but not run. The lists of harmful commands below only choose the reason that the user reads: a
//! command that is missing there is still not run, because it isn't on the list of checks either.
//!
//! A known command isn't enough. [`arguments`] holds for all of them: a path outside the repo, a
//! variable, or a word about publishing or installing in any argument makes the step remote. A
//! program that runs another one is judged by that one. In a script's or task's name every word has
//! to be known, and its arguments have to be such names too.
//!
//! The limit: a script is judged by its name. A `make test` that publishes something is not seen.
//! Only the scripts in a `package.json` are read, by [`crate::package`].

use std::collections::BTreeMap;

use preci_core::config::CheckKind;

use crate::shell::{self, Command};
use crate::{NotHere, Why};

/// What the rule for one command has to know about its step.
#[derive(Clone, Copy)]
struct Step {
    /// Its job may write to GitHub, so the repo's own scripts don't count as checks.
    job_writes: bool,
    /// The step compares the working copy with the commit, so `go generate` belongs to a check.
    compares: bool,
    /// How many folders below the root of the repo the command runs.
    depth: i32,
    /// The caller reads each script that the command starts, so the name of one doesn't have to say
    /// what it does.
    read: bool,
    /// How many programs start each other before this one.
    deep: u8,
}

/// More programs than this that start each other are not followed.
const MOST_DEEP: u8 = 20;

/// `Ok` when the step may run here. `dir` is the folder that it starts in.
pub(crate) fn judge(text: &str, dir: Option<&str>, job_writes: bool) -> Result<(), NotHere> {
    let mut worst: Option<NotHere> = None;
    let mut add = |why: Why, line: String| {
        if worst.as_ref().is_none_or(|w| rank(why) > rank(w.why)) {
            worst = Some(NotHere::new(why, line));
        }
    };
    let mut check = None;
    let mut step = Step {
        job_writes,
        compares: false,
        depth: 0,
        read: false,
        deep: 0,
    };
    if let Some(dir) = dir
        && let Err(why) = change_folder(dir, &mut step.depth)
    {
        add(why, format!("working-directory: {dir}"));
    }
    if let Some(line) = text.lines().find(|l| {
        ["$GITHUB_", "${GITHUB_", "$RUNNER_", "${RUNNER_"]
            .iter()
            .any(|v| l.contains(v))
    }) {
        add(Why::OnlyOnGitHub, line.trim().to_string());
    }
    if let Some(line) = shell::differs_in_cmd(text) {
        add(Why::Shell, line.to_string());
    }
    match shell::commands(text) {
        Some(commands) => {
            step.compares = commands
                .iter()
                .any(|c| c.words.starts_with(&["git".into(), "diff".into()]));
            // A `cd` in a subshell ends with it.
            let mut depths = vec![];
            for command in &commands {
                match command.scope {
                    1 => depths.push(step.depth),
                    -1 => step.depth = depths.pop().unwrap_or(step.depth),
                    _ => {}
                }
                if let Err(why) = one(command, &mut step) {
                    let mut line = command.words.join(" ");
                    for file in &command.writes {
                        line.push_str(&format!(" > {file}"));
                    }
                    if why == Why::Rewrites && check.is_none() {
                        let words: Vec<&str> = command.words.iter().map(String::as_str).collect();
                        let words = strip_keywords(&words).unwrap_or_default();
                        check = checking_form(words).filter(|c| !c.contains('$'));
                    }
                    add(why, line.trim().to_string());
                } else if check.is_none() {
                    check = check_in(command);
                }
            }
        }
        // Not understood, so not run. Its lines can still say what it is.
        None => {
            for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
                let words: Vec<&str> = line.split_whitespace().collect();
                add(
                    run(&words, step).err().unwrap_or(Why::Unclear),
                    line.to_string(),
                );
            }
            for piece in pieces(text) {
                let words: Vec<&str> = piece.split_whitespace().collect();
                if let Err(why) = run(&words, step)
                    && why.does_harm()
                {
                    add(why, piece.to_string());
                }
            }
        }
    }
    worst.map_or(Ok(()), |not_here| Err(NotHere { check, ..not_here }))
}

/// The parts of a text that no rule can read, each of which may be a command: those of a `case`, a
/// function or a here document.
pub(crate) fn pieces(text: &str) -> impl Iterator<Item = &str> {
    let parts = text.split(['\n', ';', '&', '|', ')', '(', '`']);
    parts.map(str::trim).filter(|p| !p.is_empty())
}

/// The same rule for one command of a script of the repo, `depth` folders below its root. The caller
/// reads the scripts that the command starts itself: those of the package managers and of the
/// programs in [`READ`], and files for the shell.
pub(crate) fn command(command: &Command, depth: usize, compares: bool) -> Result<(), Why> {
    let mut step = Step {
        job_writes: false,
        compares,
        depth: i32::try_from(depth).unwrap_or(i32::MAX),
        read: true,
        deep: 0,
    };
    let result = one(command, &mut step);
    // An odd argument doesn't make a program publish that only looks at files.
    let words: Vec<&str> = command.words.iter().map(String::as_str).collect();
    let looks = innermost(without_keywords(&words))
        .first()
        .is_some_and(|w| listed(CHECK_TOOLS, program_name(w)));
    match result {
        Err(Why::Publishes | Why::Installs) if looks => Err(Why::Unclear),
        result => result,
    }
}

/// Whether the name of a script file says that it checks something.
pub(crate) fn names_a_check_file(path: &str) -> Result<(), Why> {
    owned(
        path,
        &[],
        Step {
            job_writes: false,
            compares: false,
            depth: i32::MAX / 2,
            read: false,
            deep: 0,
        },
    )
}

/// Whether a name says that data goes away: `db:reset`, `drop-database`.
pub(crate) fn resets_data(name: &str) -> bool {
    has(name, "reset drop wipe truncate purge fresh")
        && (has(name, STORES) || has(name, "data schema tables env dotenv"))
}

/// The same for the variables that the workflow sets for a step.
pub(crate) fn judge_env(env: &BTreeMap<String, String>) -> Result<(), NotHere> {
    env.iter().try_for_each(|(name, value)| {
        // What GitHub works out is not known here. That case has a rule of its own.
        let known = if value.contains("${{") { "" } else { value };
        // The check gets the value exactly as it stands here, whatever characters it has.
        let result = match only_odd(name, known) && !known.contains(['$', '`']) {
            true => Ok(()),
            false => variable(name, known),
        };
        result.map_err(|why| NotHere::new(why, format!("{name}: {value}")))
    })
}

/// A command that may run here, as a person would type it, if it is a check and not only harmless.
fn check_in(command: &Command) -> Option<String> {
    let words: Vec<&str> = command.words.iter().map(String::as_str).collect();
    let words = strip_keywords(&words).ok()?;
    if listed(HARMLESS, words.first()?) || words.iter().any(|w| w.contains('$')) {
        return None;
    }
    let quoted = words.iter().map(|w| match w.contains(char::is_whitespace) {
        true => format!("\"{w}\""),
        false => (*w).to_string(),
    });
    let line = quoted.collect::<Vec<_>>().join(" ");
    (crate::infer_kind(&line) != CheckKind::Other).then_some(line)
}

/// The reason that is shown when a step has several.
fn rank(why: Why) -> u8 {
    match why {
        Why::Unclear => 0,
        Why::OnlyOnGitHub | Why::Shell => 1,
        _ => 2,
    }
}

fn one(command: &Command, step: &mut Step) -> Result<(), Why> {
    let words: Vec<&str> = command.words.iter().map(String::as_str).collect();
    let mut result = match strip_keywords(&words) {
        Ok(["cd" | "pushd", to]) => change_folder(to, &mut step.depth),
        // Back to wherever it was. The root is the strictest guess.
        Ok(["popd"]) => {
            step.depth = 0;
            Ok(())
        }
        Ok(words) => run(words, *step),
        Err(why) => Err(why),
    };
    for file in &command.writes {
        if ["/dev/null", "/dev/stdout", "/dev/stderr", "/dev/tty"].contains(&file.as_str()) {
            continue;
        }
        // Also a file in the repo: a step that writes `.env` would replace the user's own.
        let why = inside(file, step.depth).err().unwrap_or(Why::Unclear);
        if result.err().is_none_or(|r| rank(why) > rank(r)) {
            result = Err(why);
        }
    }
    result
}

fn change_folder(to: &str, depth: &mut i32) -> Result<(), Why> {
    if to.starts_with('-') {
        return Err(Why::Unclear);
    }
    inside(to, *depth)?;
    for part in to.split('/') {
        match part {
            "" | "." => {}
            ".." => *depth -= 1,
            _ => *depth += 1,
        }
    }
    Ok(())
}

/// Without `if`, `then` and the like, and without `NAME=value` in front, which is judged here.
fn strip_keywords<'a, 'b>(mut words: &'a [&'b str]) -> Result<&'a [&'b str], Why> {
    while let [first, rest @ ..] = words {
        match *first {
            // Goes on until somebody stops it.
            "while" if matches!(rest, ["true" | ":" | "1", ..]) => return Err(Why::Unclear),
            "until" => return Err(Why::Unclear),
            "if" | "then" | "elif" | "else" | "fi" | "while" | "do" | "done" | "!" | "{" | "}"
            | "time" | "exec" => {}
            word => match assignment(word) {
                // Alone and in lower case it is a variable of the shell, which no program gets.
                // Where it is used, it is judged.
                Some((name, value))
                    if words.iter().all(|w| assignment(w).is_some())
                        && !name.contains(|c: char| c.is_ascii_uppercase())
                        && value.contains('$') =>
                {
                    harmful(name)?;
                }
                Some((name, value)) => variable(name, value)?,
                None => break,
            },
        }
        words = rest;
    }
    Ok(words)
}

/// `NAME=value`
fn assignment(word: &str) -> Option<(&str, &str)> {
    word.split_once('=').filter(|(name, _)| {
        !name.is_empty()
            && !name.starts_with(|c: char| c.is_ascii_digit())
            && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    })
}

/// The rule for a variable that is set. One that is *used* is never known.
///
/// A name that programs read as code or as options is remote. Any other name may have a plain value
/// that no rule objects to.
fn variable(name: &str, value: &str) -> Result<(), Why> {
    known_variable(name, value)?;
    match plain_value(value) {
        true => Ok(()),
        false => Err(Why::Unclear),
    }
}

/// Whether nothing but unusual characters speaks against a variable: JSON, a `#` or a quote. An
/// option or the name of a script is more than that.
fn only_odd(name: &str, value: &str) -> bool {
    let plain = |c: char| c.is_alphanumeric() || " _-.:,/=@+*?".contains(c);
    let same: String = value
        .chars()
        .map(|c| if plain(c) { c } else { '_' })
        .collect();
    known_variable(name, value).is_ok() && !plain_value(value) && plain_value(&same)
}

fn known_variable(name: &str, value: &str) -> Result<(), Why> {
    let upper = name.to_ascii_uppercase();
    if upper.starts_with("NPM_CONFIG_") {
        return Err(Why::Settings);
    }
    if ["DESTDIR", "PREFIX"].contains(&name) {
        return Err(Why::Installs);
    }
    harmful(name)?;
    if crate::values::real_key(name, value) {
        return Err(Why::RealUsers);
    }
    harmful(value)?;
    // How a web app is built, not where it runs. For anything but a build see [`production`].
    if ["NODE_ENV", "BABEL_ENV"].contains(&name) && value == "production" {
        return Ok(());
    }
    let cache = upper.ends_with("CACHE_DIR") || upper.ends_with("_CACHE");
    let own_place = value.strip_prefix("/tmp/").filter(|_| cache);
    paths(own_place.unwrap_or(value), 0)?;
    if starts_code(&upper) {
        return Err(Why::Unclear);
    }
    match crate::values::is_a_secret(name) {
        // A project's own secret often says what it is not for.
        true => real_users(&crate::values::without_denials(value))?,
        false => real_users(value)?,
    }
    empties(name, value)?;
    let options = ["FLAGS", "OPTS", "OPTIONS", "ARGS"];
    if options.iter().any(|end| upper.ends_with(end)) {
        return match harmless_options(value) {
            true => Ok(()),
            false => Err(Why::Unclear),
        };
    }
    let ends = |ends: &str| upper.rsplit('_').next().is_some_and(|w| listed(ends, w));
    if (ends("ENV ENVIRONMENT STAGE") || upper.ends_with("ENV"))
        && !value.is_empty()
        && !listed(
            "test testing ci dev development local",
            &value.to_ascii_lowercase(),
        )
    {
        return Err(Why::Unclear);
    }
    other_computer(value, names_an_address(&upper))
}

fn plain_value(value: &str) -> bool {
    let plain = |c: char| c.is_alphanumeric() || " _-.:,/=@+*?".contains(c);
    let script = |w: &str| {
        w.rsplit_once('.').is_some_and(|(_, end)| {
            listed("sh bash js cjs mjs ts py rb pl php ps1 bat cmd exe", end)
        })
    };
    let looks_plain = !value.starts_with('-') || harmless_options(value);
    value.chars().all(plain) && looks_plain && !value.split(' ').any(script)
}

/// `RESET_DB=1`, `DROP_TABLES=true`, `DRY_RUN=false`. A seed with another number is for the tests.
fn empties(name: &str, value: &str) -> Result<(), Why> {
    let off = ["", "0", "false", "no", "off"].contains(&value.to_ascii_lowercase().as_str());
    let on = ["1", "true", "yes", "on"].contains(&value.to_ascii_lowercase().as_str());
    let words = words_of(name).join(" ");
    let dry = words.contains("dry run") || words.contains("dryrun");
    let empties = has(
        name,
        "reset drop wipe purge truncate flush migrate teardown",
    );
    match (dry && off) || (empties && !off) || (on && has(name, "seed")) {
        true => Err(Why::Unclear),
        false => Ok(()),
    }
}

/// `PGHOST`, `DATABASE_URL`, `baseUrl`
fn names_an_address(name: &str) -> bool {
    let name = name.to_ascii_uppercase();
    [
        "HOST", "HOSTS", "HOSTNAME", "ADDR", "ADDRESS", "SERVER", "ENDPOINT", "URL", "URI", "DSN",
    ]
    .iter()
    .any(|end| name.ends_with(end))
}

/// An error for an address of another computer. Without `://` only a name can say that it is one.
fn other_computer(value: &str, named: bool) -> Result<(), Why> {
    // Where every project gets its packages.
    const PACKAGES: &str = "\
        proxy.golang.org sum.golang.org registry.npmjs.org registry.yarnpkg.com index.crates.io \
        static.crates.io rubygems.org repo.maven.apache.org repo1.maven.org";
    const HERE: &str = "localhost 127.0.0.1 0.0.0.0 sqlite sqlite3 file";
    let rest = match value.split_once("://") {
        Some((kind, _)) if kind.ends_with("file") || kind.starts_with("sqlite") => return Ok(()),
        Some((_, rest)) => rest,
        None if named => value,
        None => return Ok(()),
    };
    let host = rest.split(['/', '?']).next().unwrap_or("");
    let host = host.rsplit('@').next().unwrap_or(host);
    let host = host.split([':', ',']).next().unwrap_or(host);
    match host.is_empty() || listed(HERE, host) || listed(PACKAGES, host) {
        true => Ok(()),
        false => Err(Why::Outside),
    }
}

/// Whether programs take the value of this variable for code, for a program to start, or for the
/// place where they find one.
pub(crate) fn starts_code(upper: &str) -> bool {
    const NAMES: &str = "\
        ENV BASH_ENV BASHOPTS SHELLOPTS IFS PS4 PATH PATHEXT SHELL COMSPEC EDITOR VISUAL PAGER \
        BROWSER HOME USERPROFILE PYTHONSTARTUP PYTHONHOME PERL5LIB PERL5OPT RUBYOPT RUBYLIB \
        CLASSPATH RUSTC RUSTDOC CARGO MAKEFILES PROMPT_COMMAND";
    const PARTS: &str = "\
        PRELOAD WRAPPER LINKER RUNNER COMMAND CMD EXEC HOOK HOOKS ALIAS PROFILER ASKPASS SCRIPT \
        PLUGIN PLUGINS LOADER AGENT SUDO";
    const GIT: &str = "\
        GIT_TERMINAL_PROMPT GIT_AUTHOR_NAME GIT_AUTHOR_EMAIL GIT_COMMITTER_NAME \
        GIT_COMMITTER_EMAIL";
    let starts = |prefixes: &[&str]| prefixes.iter().any(|p| upper.starts_with(p));
    listed(NAMES, upper)
        || upper.split('_').any(|part| listed(PARTS, part))
        || starts(&["LD_", "DYLD_", "BASH_FUNC", "PYTHONINSPECT"])
        || (upper.starts_with("GIT_") && !listed(GIT, upper))
}

/// `-D warnings`, `-Dwarnings -Wall`, `-Xmx2g`, `--max-old-space-size=4096`, `-mod=readonly`
fn harmless_options(value: &str) -> bool {
    let lint = |w: &str| {
        !w.is_empty()
            && w.chars()
                .all(|c| c.is_ascii_alphabetic() || "_-:".contains(c))
    };
    let number = |w: &str| {
        w.trim_end_matches(['k', 'm', 'g', 'K', 'M', 'G'])
            .parse::<u32>()
    };
    let mut words = value.split_whitespace();
    while let Some(word) = words.next() {
        let good = match word {
            "-D" | "-W" | "-A" => words.next().is_some_and(lint),
            "-mod=mod" | "-mod=vendor" | "-mod=readonly" | "-race" | "-v" => true,
            "-B" | "-ntp" | "--batch-mode" | "--no-transfer-progress" => true,
            "--experimental-vm-modules" | "--no-warnings" | "--trace-warnings" => true,
            _ if word.starts_with("-Dorg.gradle.") => {
                let value = word.split_once('=').map_or("", |(_, value)| value);
                ["true", "false"].contains(&value) || number(value).is_ok()
            }
            _ if word.starts_with("--color") => true,
            _ => {
                let size = [
                    "--max-old-space-size=",
                    "--max_old_space_size=",
                    "-Xmx",
                    "-Xms",
                ]
                .iter()
                .find_map(|o| word.strip_prefix(o));
                match (size, word.get(..2)) {
                    (Some(size), _) => number(size).is_ok(),
                    (None, Some("-D" | "-W" | "-A")) => lint(&word[2..]),
                    _ => false,
                }
            }
        };
        if !good {
            return false;
        }
    }
    true
}

/// An error for the name of a place that real people use.
fn real_users(place: &str) -> Result<(), Why> {
    match has(place, "prod prd production live staging") {
        true => Err(Why::RealUsers),
        false => Ok(()),
    }
}

/// Options in which `production` or an address means what real people use. A build only gets
/// smaller by it.
fn places(name: &str, args: &[&str]) -> Result<(), Why> {
    let said = plain(args, &[]);
    let builds = has(name, "build bundle webpack rollup esbuild parcel tsup")
        || said
            .iter()
            .take(2)
            .any(|w| listed("ci clean-install install i audit sync", w) || has(w, "build bundle"));
    let builds = builds && !name.starts_with("gradle") && !name.starts_with("mvn");
    for (i, arg) in args.iter().enumerate() {
        let before = i.checked_sub(1).map_or("", |i| args[i]);
        if !builds {
            // `-Pprod`, `-Dspring.profiles.active=prod`
            let value = arg.strip_prefix("-P").or_else(|| arg.strip_prefix("-D"));
            real_users(value.unwrap_or(arg))?;
        }
        let option = before.starts_with("--") && !before.contains('=') && names_an_address(before);
        other_computer(arg, option)?;
        // `--env host=app.example.com,x=y`, `-Ddb.url=jdbc:...`
        for piece in arg.split(',') {
            if let Some((name, value)) = piece.rsplit_once('=') {
                other_computer(value, names_an_address(name))?;
            }
        }
    }
    Ok(())
}

/// For a tool that would change the files of the project: how the same tool only checks them. A
/// check that repairs what it finds is no check, and the files here are the user's own.
struct Rewrites {
    /// These options go away.
    drop: &'static [&'static str],
    /// This one comes right after the word before it: `("format", "--check")`.
    add: Option<(&'static str, &'static str)>,
}

fn rewrites(name: &str, args: &[&str]) -> Option<Rewrites> {
    let has = |options: &[&str]| {
        args.iter().any(|a| {
            options.contains(a) || a.split_once('=').is_some_and(|(o, _)| options.contains(&o))
        })
    };
    // `cargo +nightly fmt`
    let said = plain(args, &[]);
    let first = said.iter().find(|w| !w.starts_with('+')).copied();
    let first = first.unwrap_or("");
    let add = |after: &'static str, option: &'static str| {
        let add = Some((after, option));
        Some(Rewrites { drop: &[], add })
    };
    let drop = |drop: &'static [&'static str]| has(drop).then_some(Rewrites { drop, add: None });
    let replace = |old: &'static [&'static str], after: &'static str, option: &'static str| {
        let add = Some((after, option));
        has(old).then_some(Rewrites { drop: old, add })
    };
    let missing = |options: &[&str]| !has(options);
    match (name, first) {
        ("prettier", _) => replace(&["--write", "-w"], "prettier", "--check"),
        ("ruff", "format") if missing(&["--check", "--diff"]) => add("format", "--check"),
        ("ruff", _) => drop(&["--fix", "--unsafe-fixes", "--fix-only"]),
        ("black", _) if missing(&["--check", "--diff"]) => add("black", "--check"),
        ("isort", _) if missing(&["--check", "--check-only", "-c", "--diff"]) => {
            add("isort", "--check-only")
        }
        // Their `-l` prints the files, but doesn't fail.
        ("gofmt" | "gofumpt" | "goimports", _) => has(&["-w"]).then_some(Rewrites {
            drop: &[],
            add: None,
        }),
        ("shfmt", _) => replace(&["-w"], "shfmt", "-d"),
        ("rustfmt", _) if missing(&["--check"]) => add("rustfmt", "--check"),
        ("cargo", "fmt") if missing(&["--check"]) => add("fmt", "--check"),
        ("cargo", "sort") if missing(&["--check", "-c"]) => add("sort", "--check"),
        ("dart" | "flutter", "format") if missing(&["--output", "-o"]) => {
            match has(&["--set-exit-if-changed"]) {
                true => add("format", "--output=none"),
                false => add("format", "--output=none --set-exit-if-changed"),
            }
        }
        ("deno", "fmt") if missing(&["--check"]) => add("fmt", "--check"),
        ("zig", "fmt") if missing(&["--check"]) => add("fmt", "--check"),
        ("mix", "format") if missing(&["--check-formatted", "--dry-run"]) => {
            add("format", "--check-formatted")
        }
        ("dotnet", "format") if missing(&["--verify-no-changes"]) => {
            add("format", "--verify-no-changes")
        }
        ("terraform" | "tofu", "fmt") if missing(&["-check", "--check"]) => add("fmt", "-check"),
        ("taplo", "fmt" | "format") if missing(&["--check"]) => match first {
            "fmt" => add("fmt", "--check"),
            _ => add("format", "--check"),
        },
        ("oxfmt", _) if missing(&["--check", "--list-different"]) => add("oxfmt", "--check"),
        ("dprint", "fmt") => Some(Rewrites {
            drop: &["fmt"],
            add: Some(("dprint", "check")),
        }),
        ("php-cs-fixer", "fix") if missing(&["--dry-run"]) => add("fix", "--dry-run"),
        ("pint", _) if missing(&["--test"]) => add("pint", "--test"),
        ("swiftformat", _) if missing(&["--lint", "--dryrun"]) => add("swiftformat", "--lint"),
        ("clang-format", _) => replace(&["-i"], "clang-format", "--dry-run --Werror"),
        ("rubocop" | "standardrb", _) => drop(&[
            "-a",
            "-A",
            "-x",
            "--autocorrect",
            "--autocorrect-all",
            "--auto-correct",
            "--auto-correct-all",
            "--fix",
            "--fix-layout",
            "--auto-gen-config",
        ]),
        ("ktlint", _) => drop(&["-F", "--format"]),
        ("typos" | "codespell", _) => drop(&["-w", "--write-changes"]),
        ("go", "fmt") => Some(Rewrites {
            drop: &[],
            add: None,
        }),
        ("sqlfluff", "fix" | "format") => Some(Rewrites {
            drop: &[],
            add: None,
        }),
        ("jest" | "vitest" | "playwright" | "ava" | "bun" | "npm" | "pnpm" | "yarn", _)
            if first != "install" && first != "add" =>
        {
            // New snapshots turn a failing test green.
            drop(&[
                "-u",
                "--updateSnapshot",
                "--update-snapshots",
                "--update-snapshot",
                "--fix",
                "--write",
            ])
        }
        _ => drop(&[
            "--fix",
            "--write",
            "--unsafe",
            "--apply",
            "--apply-unsafe",
            "--autocorrect",
            "--auto-correct",
            "--in-place",
            "--inplace",
            "--reformat",
        ]),
    }
}

/// The command that only checks: `prettier --check .` for `prettier --write .`
pub(crate) fn checking_form(words: &[&str]) -> Option<String> {
    // Nobody writes such a command, and each word is compared with all others.
    if words.len() > 500 {
        return None;
    }
    let mut all = words.iter().enumerate().filter_map(|(i, word)| {
        let name = tool_name(word);
        let name = name
            .split('@')
            .next()
            .filter(|n| !n.is_empty())
            .unwrap_or(name);
        rewrites(name, &words[i + 1..]).map(|r| (i, r))
    });
    // The rule of the tool itself, not of the `npx` in front of it.
    let first = all.next()?;
    let (at, found) = match first.1.add {
        Some(_) => first,
        None => all.find(|(_, r)| r.add.is_some()).unwrap_or(first),
    };
    if found.drop.is_empty() && found.add.is_none() {
        return None;
    }
    let mut out = vec![];
    let mut add = found.add;
    for (i, word) in words.iter().enumerate() {
        let option = word.split('=').next().unwrap_or(word);
        if i > at && found.drop.contains(&option) {
            continue;
        }
        let quoted = word.contains(|c: char| c.is_whitespace() || "*{}|&;<>()".contains(c));
        out.push(match quoted {
            true => format!("\"{word}\""),
            false => (*word).to_string(),
        });
        if i >= at
            && let Some((after, option)) = add
            && (*word == after || (i == at && tool_name(word).split('@').next() == Some(after)))
        {
            out.push(option.to_string());
            add = None;
        }
    }
    // `npm run lint --` without the option that it was for.
    if out.last().is_some_and(|w| w == "--") {
        out.pop();
    }
    Some(out.join(" "))
}

/// Checks, whatever files and options they get. [`arguments`] still holds.
const CHECK_TOOLS: &str = "\
    eslint prettier tsc vue-tsc svelte-check vitest jest mocha ava tap karma biome oxlint \
    stylelint xo standard knip depcheck madge publint attw tsd size-limit commitlint \
    markdownlint markdownlint-cli markdownlint-cli2 cspell webpack rollup tsup esbuild pytest \
    mypy pyright basedpyright ruff black isort flake8 pylint bandit codespell \
    yamllint djlint sqlfluff vulture pydocstyle interrogate unittest compileall doctest gofmt \
    gofumpt goimports golangci-lint staticcheck govulncheck gotestsum rustfmt cargo-nextest \
    typos taplo ctest clang-format clang-tidy cppcheck rustc rspec rubocop standardrb brakeman \
    erblint reek phpunit phpstan phpcs php-cs-fixer psalm pest pint ktlint detekt checkstyle \
    swiftlint swiftformat credo shellcheck shfmt bats hadolint actionlint zizmor tflint dprint \
    ajv check-jsonschema diff cmp";

/// Do nothing that lasts, whatever their arguments are. They are the glue around checks.
const HARMLESS: &str = "\
    echo printf true false : test [ [[ set shopt unset read shift return exit break continue \
    wait sleep ulimit umask ls cat head tail wc cut tr grep egrep fgrep pwd date uname \
    whoami id which type basename dirname realpath readlink sha256sum shasum md5sum printenv \
    nproc df du for select";

/// The same, but they can also write a file.
const HARMLESS_IN_THE_REPO: &str = "sort uniq jq seq mkdir";

/// Every word after the options has to name a check: `make lint test`, `./gradlew check`.
const TASK_RUNNERS: &str = "\
    make gmake just task rake invoke inv gradle gradlew turbo nx lerna sbt ninja mage ant zig \
    lein";

/// The first word after the options has to name a check: `next build`, `flutter test`.
const SUBCOMMANDS: &str = "\
    vite next nuxt nuxi astro ng parcel remix rsbuild storybook docusaurus vitepress mkdocs \
    playwright cypress buf deno dart flutter swift bazel bazelisk stack cabal mix \
    hatch pdm poetry meson rails trunk dotnet moon artisan redocly pre-commit composer";

/// Get what the project needs. Their first word may be `install` or, for a dry run, `publish`.
const PACKAGE_MANAGERS: &str = "npm pnpm yarn bun cargo poetry pdm pipenv composer rye";

/// Publish, deploy, change infrastructure or tell somebody, whatever their arguments are.
const PUBLISHERS: &str = "\
    aws gcloud az gsutil s3cmd rclone rsync scp ssh sftp ftp lftp wrangler vercel netlify \
    firebase fly flyctl heroku railway surge gh-pages eas fastlane sentry-cli codecov \
    codecovcli coveralls twine goreleaser semantic-release release-it changeset release-plz \
    vsce ovsx kubectl pulumi cdk sam serverless sls ansible-playbook ansible argocd flux \
    helmfile skaffold eksctl doctl cosign skopeo crane mail sendmail kamal cap np auto dpl";

/// Install software on the machine, whatever their arguments are.
const INSTALLERS: &str = "\
    apt apt-get dpkg aptitude apk dnf yum rpm zypper pacman snap flatpak brew port choco \
    winget scoop nvm fnm volta asdf sdk corepack pipx conda mamba rustup msiexec \
    cargo-binstall sudo doas";

/// Change the machine's settings, whatever their arguments are.
const SETTINGS: &str = "\
    systemctl service launchctl sysctl defaults reg setx netsh update-alternatives useradd \
    usermod groupadd chown mount umount locale-gen xcode-select security iptables crontab \
    ssh-add ssh-keyscan";

/// Maven's phases up to `verify`, and goals of plugins that only look.
const MAVEN_GOALS: &str = "\
    clean validate compile test-compile test package verify integration-test spotless:check \
    checkstyle:check checkstyle:checkstyle pmd:check pmd:cpd-check spotbugs:check \
    enforcer:enforce jacoco:report jacoco:check surefire:test failsafe:verify \
    failsafe:integration-test dependency:analyze dependency:tree formatter:validate \
    license:check javadoc:javadoc";

/// The name of a script or task has to have one of these.
const CHECK_WORDS: &str = "\
    test tests testing runtests spec specs ci check checks lint linter linters linting format \
    formatting fmt prettier eslint type types typecheck typing typings tsc build builds \
    compile verify verifies validate unit e2e integration smoke coverage cov audit analyze \
    analyse analysis style clippy vet quality qa jest vitest pytest mypy ruff rspec rubocop \
    phpunit phpstan cypress playwright assemble credo dialyzer unittest breaking spotless \
    checkstyle classes ktlint detekt";

/// Its other words have to be among these. `build:s3` is not known to be a check.
const PLAIN_WORDS: &str = "\
    a all and app apps api backend bash browser browsers changed chrome cjs cli client code \
    component components core css debug default dev doc docs dts esm example examples fast \
    file files firefox for frontend full go headless host html in java js json jsx kotlin lib \
    libs linux local macos main markdown md module modules no node of only parallel php project \
    projects py python quick race report ruby run rs rust sh shell short source src strict \
    suite suites system the ts tsx ubuntu ui verbose wasm web windows with workspace workspaces yaml \
    yml";

/// In a job's name.
const PUBLISH_WORDS: &str = "\
    deploy deploys deployed deployment redeploy undeploy publish publishes publisher \
    publishing release releases releasing prerelease push pushes upload uploads uploader \
    notify notifies notification notifications announce promote rollout rollback ship \
    provision destroy slack discord email submit";

/// Say what happens wherever they stand in a word: `DeployOnBuild`, `-Pdeploy`, `prerelease`.
const PUBLISH_PARTS: [&str; 7] = [
    "deploy", "publish", "release", "push", "upload", "notif", "apply",
];

/// These only do as a word of their own.
const HARMFUL_WORDS: &str = "\
    announce promote rollout rollback ship send provision destroy slack discord email submit \
    jib s3 gs gcs sonar sonarqube dockerhub pypi pastebin sign bump";

/// The words of `test:unit`, `type-check` and `testDebugUnitTest`, in lower case.
pub(crate) fn words_of(name: &str) -> Vec<String> {
    let mut out = vec![String::new()];
    let mut lower_before = false;
    for c in name.chars() {
        if !c.is_ascii_alphanumeric() || (c.is_ascii_uppercase() && lower_before) {
            out.push(String::new());
        }
        if c.is_ascii_alphanumeric() {
            out.last_mut()
                .expect("never empty")
                .push(c.to_ascii_lowercase());
        }
        lower_before = c.is_ascii_lowercase();
    }
    out.retain(|w| !w.is_empty());
    out
}

/// Whether every command of a step is known to check nothing, such as `git config` or `apt-get
/// install`. Only then may the step be left out of the user's file. Signoff knows only the checks
/// in that file, so it would mark a commit although a check that is missing there never ran. What
/// is not understood counts as a check.
pub(crate) fn surely_no_check(text: &str) -> bool {
    shell::commands(text).is_some_and(|commands| {
        commands.iter().all(|c| {
            let words: Vec<&str> = c.words.iter().map(String::as_str).collect();
            prepares_or_publishes(&words)
        })
    })
}

/// `echo "all good"`
pub(crate) fn says_only(text: &str) -> bool {
    shell::commands(text).is_some_and(|commands| {
        commands.iter().all(|c| {
            let words: Vec<&str> = c.words.iter().map(String::as_str).collect();
            let words = without_keywords(&words);
            c.writes.is_empty()
                && match words {
                    [] | ["git", "status", ..] => true,
                    [first, ..] => listed("echo printf true : set", first),
                }
        })
    })
}

/// `echo "add a changelog"; exit 1`: its condition is all that it knows.
pub(crate) fn only_fails(text: &str) -> bool {
    let commands = shell::commands(text).unwrap_or_default();
    let words = commands
        .iter()
        .filter_map(|c| c.words.first())
        .map(String::as_str);
    let words: Vec<&str> = words.collect();
    words
        .iter()
        .all(|w| listed("echo printf set exit false", w))
        && words.iter().any(|w| listed("exit false", w))
}

/// `test -f dist/index.html`, `test "$(uname -m)" = x86_64`: it looks at files or at the computer
/// with the words of the shell, and starts nothing that knows the project.
pub(crate) fn only_looks(text: &str) -> bool {
    const LOOKS: &str = "\
        test [ [[ echo printf true false : set exit find grep ls cat head tail wc sort uniq jq seq for \
        uname arch";
    let commands = shell::commands(text).unwrap_or_default();
    !commands.is_empty()
        && commands.iter().all(|c| {
            let words: Vec<&str> = c.words.iter().map(String::as_str).collect();
            match without_keywords(&words) {
                [] => true,
                ["git", what, ..] => listed("status diff", what),
                [first, ..] => listed(LOOKS, first),
            }
        })
}

fn prepares_or_publishes(words: &[&str]) -> bool {
    const KEYWORDS: &str = "if then elif else fi while until do done ! { } time exec sudo doas env";
    // `test`, `[`, `exit`, `false` and `grep` are not here: a step can fail by them.
    const GLUE: &str = "\
        echo printf true : set shopt unset read shift continue break wait sleep ulimit umask ls \
        cat head tail wc cut tr pwd date uname whoami id type basename dirname realpath readlink \
        sha256sum shasum nproc df du for select cd pushd popd export mkdir rmdir cp mv rm ln tee \
        touch chmod chown tar unzip zip sort uniq seq kill";
    // Whatever their arguments are.
    const SENDS: &str = "codecov codecovcli coveralls mail sendmail scp rsync gh-pages sentry-cli";
    const SETS: &str = "\
        sysctl defaults reg setx netsh update-alternatives useradd usermod groupadd mount umount \
        locale-gen xcode-select security iptables crontab ssh-add ssh-keyscan";
    const PREPARES: &str = "\
        install update upgrade add remove uninstall component target toolchain default show use \
        enable prepare create activate init config override set tap link key refresh";
    const PUBLISHES: &str = "\
        deploy publish push upload sync cp mv login logout delete apply rollout release";
    // The same programs can also check something.
    const CHECKS: &str = "\
        test tests check validate verify lint preview plan diff run exec --check --dry-run -n \
        --dryrun --validate --dry --exit-code --snapshot --skip --skip-publish --no-execute \
        --syntax-check";
    let start = words
        .iter()
        .position(|w| assignment(w).is_none() && !listed(KEYWORDS, w));
    // Only `fi`, or `NAME=value`.
    let Some(words) = start.map(|i| &words[i..]) else {
        return true;
    };
    let (name, args) = (tool_name(words[0]), &words[1..]);
    let said = plain(args, &["-R", "--repo", "-C", "-c"]);
    let first = said.first().copied().unwrap_or("");
    let second = said.get(1).copied().unwrap_or("");
    let is = |list: &str| listed(list, first);
    let checks = args
        .iter()
        .any(|a| listed(CHECKS, a.split('=').next().unwrap_or(a)));
    // `pip install .` and `go install ./...` build the project itself, and can fail by it.
    let own_code = args.iter().any(|a| {
        *a == "." || *a == "--path" || ["./", "../", ".["].iter().any(|p| a.starts_with(p))
    });
    let publishes = said.iter().take(3).any(|w| listed(PUBLISHES, w));
    match name {
        _ if listed(GLUE, name) || listed(SETS, name) => true,
        _ if own_code && listed("install i add", first) => false,
        "go" if first == "install" && second.is_empty() => false,
        "git" if args.contains(&"foreach") => false,
        _ if listed(SENDS, name) => !checks,
        "source" | "." => first.ends_with("/activate"),
        "git" => is("\
            config add commit push tag fetch checkout switch pull clone submodule lfs remote init \
            rev-parse log describe branch"),
        // To a file. Without one it can be a test of a server.
        "curl"
            if args.iter().any(|a| {
                ["/dev/null", "localhost", "127.0.0.1", "[::1]"]
                    .iter()
                    .any(|own| a.contains(own))
            }) =>
        {
            false
        }
        "curl" => args.iter().any(|a| {
            ["--output", "--remote-name"].contains(a)
                || (!a.starts_with("--") && a.starts_with('-') && a.ends_with(['o', 'O']))
        }),
        "systemctl" | "service" => {
            let last = said.last().copied().unwrap_or("");
            listed("start stop restart enable disable", first) || listed("start stop restart", last)
        }
        "gh" => {
            let edits = listed(
                "create upload edit delete download comment merge close login",
                second,
            );
            is("release pr issue auth cache label run") && edits
        }
        "docker" | "podman" => is("login logout push tag pull"),
        "helm" => is("repo upgrade install push package registry") && !checks,
        "npm" | "pnpm" | "yarn" | "bun" => {
            // `yarn` alone installs.
            let installs = first.is_empty() && name == "yarn" && args.is_empty();
            !checks
                && (installs
                    || is(
                        "ci clean-install install i add login logout publish config set cache version \
                           dist-tag link global",
                    ))
        }
        "npx" | "pnpx" | "bunx" => {
            is("playwright cypress puppeteer") && listed("install install-deps", second)
        }
        "playwright" | "cypress" | "pre-commit" => is("install install-deps"),
        "pip" | "pip3" => is("install download config cache uninstall"),
        "python" | "python3" | "py" => match args {
            ["-m", "pip", rest @ ..] => prepares_or_publishes(&[&["pip"], rest].concat()),
            ["-m", "venv" | "virtualenv" | "ensurepip", ..] => true,
            _ => false,
        },
        "uv" => {
            !checks
                && (is("sync venv publish cache") || (is("pip tool python") && second == "install"))
        }
        "poetry" | "pdm" | "pipenv" | "bundle" | "gem" | "composer" => {
            !checks && is("install config publish push self sync")
        }
        "cargo" => !checks && is("install binstall publish login fetch generate-lockfile"),
        "go" => is("install env version") || (first == "mod" && second == "download"),
        "dotnet" => {
            is("restore")
                || (is("tool nuget workload") && listed("install restore push add", second))
        }
        "mix" => is("deps.get local.hex local.rebar"),
        "flutter" | "dart" => is("config precache") || (first == "pub" && second == "get"),
        _ if listed(INSTALLERS, name) => {
            let runs = said.iter().skip(1).any(|w| listed("run exec", w));
            listed(PREPARES, first) && !runs && !checks
        }
        _ if listed(PUBLISHERS, name) => publishes && !checks,
        "semantic-release" => !checks,
        _ => false,
    }
}

/// Whether a step only reads the source: formatters, linters and type checks, by the program and
/// not by the name of a script. Such a step needs no database, whatever its job has.
pub(crate) fn only_reads(text: &str) -> bool {
    let commands = shell::commands(text).unwrap_or_default();
    let mut reads = false;
    let all = commands.iter().all(|c| {
        let words: Vec<&str> = c.words.iter().map(String::as_str).collect();
        match strip_keywords(&words) {
            Ok([]) => true,
            Ok([name, ..]) if listed(HARMLESS, name) => true,
            Ok(words) => {
                let good = reads_source(words);
                reads |= good;
                good
            }
            Err(_) => false,
        }
    });
    all && reads
}

fn reads_source(words: &[&str]) -> bool {
    const READS: &str = "\
        eslint prettier tsc vue-tsc svelte-check biome oxlint stylelint xo standard knip depcheck \
        madge commitlint markdownlint markdownlint-cli markdownlint-cli2 cspell mypy pyright \
        basedpyright ruff black isort flake8 pylint bandit codespell yamllint djlint sqlfluff \
        vulture pydocstyle gofmt gofumpt goimports golangci-lint staticcheck govulncheck rustfmt \
        typos taplo clang-format clang-tidy cppcheck rubocop standardrb brakeman erblint reek \
        phpstan phpcs php-cs-fixer psalm pint ktlint detekt checkstyle swiftlint swiftformat \
        shellcheck shfmt hadolint actionlint zizmor tflint dprint ajv check-jsonschema diff cmp";
    let [program, args @ ..] = words else {
        return false;
    };
    // What follows the options is the program: `npx --yes prettier@3 --check .`
    let inner = |args: &[&str]| {
        let start = args.iter().position(|a| !a.starts_with('-'));
        start.is_some_and(|i| {
            let spec = args[i].strip_prefix('@').unwrap_or(args[i]);
            let name = spec.rsplit('/').next().unwrap_or(spec);
            let name = name.split('@').next().unwrap_or(name);
            reads_source(&[&[name], &args[i + 1..]].concat())
        })
    };
    let name = tool_name(program);
    match (name, args) {
        ("npx" | "bunx" | "pnpx" | "uvx", rest)
        | ("npm" | "pnpm" | "yarn" | "bun", ["exec" | "x" | "dlx", rest @ ..])
        | ("uv" | "poetry" | "pdm" | "pipenv" | "rye", ["run", rest @ ..])
        | ("bundle", ["exec" | "exe" | "ex" | "e", rest @ ..])
        | ("python" | "python3" | "py", ["-m", rest @ ..]) => inner(rest),
        // A script of that name is nearly always the tool itself.
        ("yarn" | "pnpm", [tool, ..]) => listed(READS, tool),
        ("cargo", [toolchain, rest @ ..]) if toolchain.starts_with('+') => {
            reads_source(&[&["cargo"], rest].concat())
        }
        ("cargo", [command, ..]) => listed("fmt clippy check deny audit machete sort", command),
        ("go", [command, ..]) => listed("vet", command),
        ("git", ["diff", ..]) => true,
        ("terraform" | "tofu", [command, ..]) => listed("fmt validate", command),
        ("helm" | "buf" | "deno", ["lint", ..]) | ("deno" | "zig", ["fmt", ..]) => true,
        ("dart" | "flutter", [command, ..]) => listed("format analyze", command),
        ("mix", [command, ..]) => listed("format credo", command),
        ("dotnet", ["format", ..]) => true,
        _ => listed(READS, name),
    }
}

/// Whether a variable says where a service of the job is: `DATABASE_URL`, `PGHOST`.
pub(crate) fn names_a_service(name: &str, value: &str) -> bool {
    names_a_store(name) || value.contains("://") || names_an_address(name)
}

const STORES: &str = "\
    database db postgres postgresql pg mysql mariadb redis mongo mongodb rabbitmq amqp kafka \
    elasticsearch opensearch memcached minio mssql sqlserver clickhouse cassandra neo4j valkey";

pub(crate) fn names_a_store(name: &str) -> bool {
    has(name, STORES) || name.starts_with("PG")
}

/// The line of a step that starts a database or other containers, which later steps then use.
pub(crate) fn starts_a_service(text: &str) -> Option<String> {
    let starts = |words: &[&str]| {
        let words = match words {
            ["sudo", rest @ ..] => rest_from(rest, &["-u"]).unwrap_or_default(),
            words => words,
        };
        let [program, args @ ..] = words else {
            return false;
        };
        let said = plain(args, &["-f", "--file", "-p", "--project-name", "--profile"]);
        let says = |w: &str| said.contains(&w);
        // One that stays in front has ended before the next step.
        let detached = args.iter().any(|a| {
            *a == "--detach" || (a.starts_with('-') && !a.starts_with("--") && a.contains('d'))
        });
        let store = args.iter().any(|a| has(a, STORES));
        match tool_name(program) {
            "docker" | "podman" | "nerdctl" => match said.first() {
                Some(&"compose") => says("up") || says("start"),
                Some(&"run") => detached || store,
                Some(&"start") => true,
                _ => false,
            },
            "docker-compose" | "podman-compose" => says("up") || says("start"),
            "systemctl" | "service" | "brew" | "pg_ctl" | "pg_ctlcluster" => {
                says("start") || says("restart") || args.contains(&"--now")
            }
            "supabase" => says("start"),
            "npx" | "bunx" | "pnpx" | "pnpm" | "yarn" => says("supabase") && says("start"),
            "mysqld" | "mysqld_safe" | "mongod" | "redis-server" | "postgres" => true,
            _ => program.starts_with("/etc/init.d/") && says("start"),
        }
    };
    match shell::commands(text) {
        Some(commands) => commands.iter().find_map(|c| {
            let words: Vec<&str> = c.words.iter().map(String::as_str).collect();
            starts(without_keywords(&words)).then(|| words.join(" "))
        }),
        // Such as a here document. Each line may be a command.
        None => text.lines().map(str::trim).find_map(|line| {
            let words: Vec<&str> = line.split_whitespace().collect();
            starts(without_keywords(&words)).then(|| line.to_string())
        }),
    }
}

/// `ankane/setup-postgres`, `hoverkraft-tech/compose-action`
pub(crate) fn action_starts_a_service(uses: &str) -> bool {
    let name = uses.split('@').next().unwrap_or(uses);
    let own = name.split_once('/').map_or(name, |(_, own)| own);
    has(own, STORES) || has(own, "compose")
}

/// A variable with the address of a database on this computer. Hosted CI starts one there, in a way
/// that nobody may have thought of. Here it would be the user's own.
pub(crate) fn local_store(text: &str, env: &BTreeMap<String, String>) -> Option<String> {
    let local = |name: &str, value: &str| {
        let kind = value.split_once("://").map_or("", |(kind, _)| kind);
        let here = ["localhost", "127.0.0.1", "0.0.0.0", "[::1]"];
        !crate::values::dummy_store(value)
            && (names_a_store(name) || has(kind, STORES))
            && here.iter().any(|h| value.contains(h))
    };
    let from_job = env.iter().find(|(name, value)| local(name, value));
    from_job
        .map(|(name, value)| format!("{name}: {value}"))
        .or_else(|| {
            let commands = shell::commands(text)?;
            let mut words = commands.iter().flat_map(|c| &c.words);
            let found = words.find(|w| assignment(w).is_some_and(|(n, v)| local(n, v)));
            found.cloned()
        })
}

/// `NODE_ENV=production` for something else than a build. Many tools pick the production database by
/// that name.
pub(crate) fn production(text: &str, env: &BTreeMap<String, String>) -> Option<NotHere> {
    let sets = |name: &str, value: &str| {
        ["NODE_ENV", "BABEL_ENV"].contains(&name) && value == "production"
    };
    let mut everywhere = env.iter().any(|(name, value)| sets(name, value));
    for command in shell::commands(text)? {
        let all: Vec<&str> = command.words.iter().map(String::as_str).collect();
        let words = without_keywords(&all);
        let set = all
            .iter()
            .any(|w| assignment(w).is_some_and(|(name, value)| sets(name, value)));
        let exports = matches!(words, [] | ["export" | "declare", ..]);
        everywhere |= set && exports;
        let glue = words
            .first()
            .is_none_or(|w| exports || listed(HARMLESS, w) || *w == "cd");
        if (set || everywhere) && !glue && !builds(words) && !reads_source(words) {
            return Some(NotHere {
                is_check: true,
                ..NotHere::new(
                    Why::RealUsers,
                    format!("NODE_ENV=production {}", words.join(" ")),
                )
            });
        }
    }
    None
}

/// `npm run build`, `npx vite build`, `webpack`, and `npm ci` before them.
fn builds(words: &[&str]) -> bool {
    let words = match words {
        ["env", rest @ ..] => rest,
        words => words,
    };
    let said: Vec<&str> = words
        .iter()
        .copied()
        .filter(|w| !w.starts_with('-') && assignment(w).is_none())
        .collect();
    let tests = "test tests e2e spec jest vitest mocha playwright cypress";
    let build = "build bundle compile webpack rollup esbuild parcel tsup tsc";
    let installs = said
        .get(1)
        .is_some_and(|w| listed("ci clean-install install i", w));
    !said.iter().any(|w| has(w, tests))
        && (said.iter().any(|w| has(w, build)) || (installs && listed(PACKAGE_MANAGERS, said[0])))
}

/// The command itself, without `if` or `NAME=value` in front. Nothing is judged.
pub(crate) fn without_keywords<'a, 'b>(mut words: &'a [&'b str]) -> &'a [&'b str] {
    const KEYWORDS: &str = "if then elif else fi while until do done ! { } time exec";
    while let [first, rest @ ..] = words
        && (listed(KEYWORDS, first) || assignment(first).is_some())
    {
        words = rest;
    }
    words
}

/// Why a text in a script of another language does harm, if a shell starts it. It may as well be
/// prose, so only the programs that surely do count.
pub(crate) fn surely_harmful(words: &[&str]) -> Option<Why> {
    let words = innermost(without_keywords(words));
    let (program, args) = words.split_first()?;
    let name = program_name(program);
    let said = plain(args, &[]);
    let first = said.first().copied().unwrap_or("");
    let says = |list: &str| said.iter().take(2).any(|w| listed(list, w));
    let publishes = match name {
        _ if dry_run(args) => false,
        "npm" | "pnpm" | "yarn" | "bun" | "cargo" | "poetry" | "uv" | "lerna" | "nx" => {
            says("publish unpublish") && !first.starts_with("run")
        }
        "git" | "docker" | "podman" | "helm" => first == "push",
        "gh" => {
            first == "signoff" || (listed("release pr", first) && says("create merge upload edit"))
        }
        "aws" | "gsutil" | "gcloud" | "kubectl" | "terraform" | "vercel" | "netlify"
        | "wrangler" | "firebase" | "flyctl" | "heroku" | "serverless" | "sst" | "kamal"
        | "cap" | "twine" => {
            says("deploy apply destroy cp sync rm publish upload push delete rollout")
        }
        _ => false,
    };
    publishes.then_some(Why::Publishes)
}

/// What a launcher starts: a program with its arguments, or a text for the shell.
pub(crate) enum Inner<'a, 'b> {
    Words(&'a [&'b str]),
    Text(&'b str),
}

/// The programs that run another one: `yarn x`, `pnpm --filter y exec`, `dotenv -e f --`, `sh -c`,
/// `uv run --group g`. This takes off one of them, and is the only place that knows them. The `bool`
/// says that the program may start in another folder.
pub(crate) fn launched<'a, 'b>(words: &'a [&'b str]) -> Option<(Inner<'a, 'b>, bool)> {
    let (program, args) = words.split_first()?;
    let some = |rest: Option<&'a [&'b str]>| rest.map(|rest| (Inner::Words(rest), false));
    // The package that is run: `npx -p x y`, `npx -c "x && y"`.
    let package = |args: &'a [&'b str], moved: bool| {
        if let Some(i) = args.iter().position(|a| *a == "-c" || *a == "--call")
            && args[..i].iter().all(|a| a.starts_with('-'))
        {
            return Some((Inner::Text(args.get(i + 1)?), moved));
        }
        let rest = rest_from(args, &["-p", "--package", "--from", "--with", "--python"])?;
        Some((Inner::Words(rest), moved))
    };
    let after_dashes =
        |args: &'a [&'b str], valued: &[&str]| match args.iter().position(|a| *a == "--") {
            Some(i) => Some(&args[i + 1..]).filter(|rest| !rest.is_empty()),
            None => rest_from(args, valued),
        };
    const PROJECT: &[&str] = &[
        "--with",
        "--extra",
        "--group",
        "--python",
        "-p",
        "--only-group",
        "--package",
        "--env-file",
        "--directory",
        "--project",
        "-e",
        "--environment",
    ];
    match tool_name(program) {
        "npx" | "bunx" | "pnpx" | "uvx" => package(args, false),
        manager @ ("npm" | "pnpm" | "yarn" | "bun") => {
            let valued = match manager {
                "npm" => &MOVES[..],
                _ => &MOVES[..MOVES.len() - 1],
            };
            let rest = rest_from(args, valued)?;
            let moved = args[..args.len() - rest.len()]
                .iter()
                .any(|a| MOVES.contains(&a.split('=').next().unwrap_or(a)) || *a == "-r");
            match rest {
                ["exec" | "x" | "dlx", rest @ ..] => package(rest, moved),
                ["workspace", _, "exec", rest @ ..] if manager == "yarn" => package(rest, true),
                // `yarn workspace a b` is `yarn b` in that folder.
                ["workspace", _, rest @ ..] if manager == "yarn" => {
                    let own = rest.first().is_some_and(|w| !listed(MANAGERS_OWN, w));
                    own.then_some((Inner::Words(rest), true))
                }
                // A script or a program. The caller has looked for the script.
                [tool, ..] if manager != "npm" && !listed(MANAGERS_OWN, tool) => {
                    Some((Inner::Words(rest), moved))
                }
                _ => None,
            }
        }
        "cross-env" | "env" | "cross-env-shell" => {
            let start = args
                .iter()
                .position(|w| !w.starts_with('-') && assignment(w).is_none())?;
            let rest = &args[start..];
            match (tool_name(program), rest) {
                ("cross-env-shell", [text]) if text.contains(' ') => {
                    Some((Inner::Text(text), false))
                }
                _ => some(Some(rest)),
            }
        }
        "dotenv" | "dotenvx" | "env-cmd" | "doppler" | "infisical" | "op" => {
            let valued = [
                "-e",
                "-f",
                "-v",
                "--file",
                "--environments",
                "-p",
                "-c",
                "--config",
            ];
            let rest = after_dashes(args, &valued)?;
            match rest {
                ["run", rest @ ..] => some(rest_from(rest, &valued)),
                rest => some(Some(rest)),
            }
        }
        "bash" | "sh" | "zsh" | "dash" => {
            let flags = args
                .iter()
                .take_while(|a| a.starts_with(['-', '+']))
                .count();
            let runs = args[..flags]
                .iter()
                .any(|a| !a.starts_with("--") && a.contains('c'));
            let text = args.get(flags).filter(|_| runs)?;
            Some((Inner::Text(text), false))
        }
        "firebase" if args.contains(&"emulators:exec") => {
            let text = args.last().filter(|t| **t != "emulators:exec")?;
            Some((Inner::Text(text), false))
        }
        "cmd" if matches!(args, ["/c" | "/C", _, ..]) => some(Some(&args[1..])),
        "uv" => match rest_from(args, PROJECT)? {
            ["run", rest @ ..] => some(rest_from(rest, PROJECT)),
            ["tool", "run", rest @ ..] => package(rest, false),
            _ => None,
        },
        "poetry" | "pdm" | "pipenv" | "rye" | "hatch" => match rest_from(args, PROJECT)? {
            ["run", rest @ ..] => some(rest_from(rest, PROJECT)),
            _ => None,
        },
        "bundle" => match args {
            ["exec" | "exe" | "ex" | "e", rest @ ..] => some(rest_from(rest, &[])),
            _ => None,
        },
        "timeout" => {
            let rest = rest_from(args, &["-k", "-s", "--signal", "--kill-after"])?;
            some(rest_from(&rest[1..], &[]))
        }
        "nice" => some(rest_from(args, &["-n"])),
        "xvfb-run" => some(rest_from(args, &["-s", "-n", "--server-args", "-e"])),
        "time" | "nohup" | "exec" | "command" | "stdbuf" | "setsid" => some(rest_from(args, &[])),
        "sudo" | "doas" => some(rest_from(args, &["-u", "-g"])),
        "c8" | "nyc" => {
            let valued = [
                "-r",
                "--reporter",
                "-x",
                "--exclude",
                "-n",
                "--include",
                "-o",
            ];
            let rest = rest_from(args, &valued)?;
            (!listed("report check-coverage merge", rest[0])).then_some((Inner::Words(rest), false))
        }
        "xargs" => some(rest_from(args, &["-n", "-P", "-I", "-L", "-d"])),
        "coverage" if matches!(args, ["run", ..]) => some(
            rest_from(&args[1..], &["-m"]).or(args
                .iter()
                .position(|a| *a == "-m")
                .and_then(|i| args.get(i + 1..))),
        ),
        "python" | "python3" | "py" => {
            let start = args
                .iter()
                .position(|a| *a == "-m" || !a.starts_with('-'))?;
            match &args[start..] {
                ["-m", rest @ ..] if !rest.is_empty() => some(Some(rest)),
                ["manage.py" | "./manage.py", ..] => some(Some(&args[start..])),
                _ => None,
            }
        }
        "php" | "ruby" => {
            let rest = rest_from(args, &["-d"])?;
            let own =
                listed("artisan bin/rails bin/rake", rest[0]) || rest[0].contains("vendor/bin/");
            own.then_some((Inner::Words(rest), false))
        }
        _ => None,
    }
    .filter(|(inner, _)| !matches!(inner, Inner::Words([])))
}

/// The commands of a package manager itself, which can't name a script unless `run` stands before.
const MANAGERS_OWN: &str = "\
    add audit bin cache config create dedupe deploy dist-tag dlx exec fetch import info init install \
    i link list login logout ls node npm outdated owner pack patch plugin prune publish rebuild \
    remove rm root run run-script self-update set setup store t tag team test tst uninstall unlink \
    unplug up update upgrade version versions why workspace workspaces x ci pm global";

/// `yarn audit`, `pnpm add`: no script of that name runs.
pub(crate) fn is_own_command(word: &str) -> bool {
    listed(MANAGERS_OWN, word)
}

/// Whether a command only reads the source. `None` for one that only prepares or prints.
pub(crate) fn source_only(words: &[&str]) -> Option<bool> {
    match words {
        [] => None,
        [name, ..] if listed(HARMLESS, name) => None,
        words => Some(reads_source(words) || reads_source(innermost(words))),
    }
}

/// Options of the package managers that name another folder or package. The last one is only npm's.
pub(crate) const MOVES: [&str; 8] = [
    "--prefix",
    "-C",
    "--dir",
    "--cwd",
    "--filter",
    "-F",
    "--workspace",
    "-w",
];

/// What is started in the end, behind all launchers. A text for the shell is not looked into.
pub(crate) fn innermost<'a, 'b>(mut words: &'a [&'b str]) -> &'a [&'b str] {
    for _ in 0..MOST_DEEP {
        match launched(words) {
            Some((Inner::Words(rest), _)) => words = without_keywords(rest),
            _ => break,
        }
    }
    words
}

/// `biome` of `@biomejs/biome@1`, and `jest` of `./node_modules/.bin/jest`.
pub(crate) fn program_name(program: &str) -> &str {
    let name = match program.starts_with('@') {
        true => program.rsplit('/').next().unwrap_or(program),
        false => tool_name(program),
    };
    name.split('@')
        .next()
        .filter(|n| !n.is_empty())
        .unwrap_or(name)
}

/// Whether the title that a person gave a step names a check: `Check install.sh`, but not
/// `Install test tools`.
pub(crate) fn title_names_a_check(title: &str) -> bool {
    const DOES: &str = "\
        install set setup upload download publish deploy release push login log start stop create \
        notify cache restore save prepare configure add send comment tag merge";
    let words = words_of(title);
    let told = words
        .iter()
        .find(|w| listed(CHECK_WORDS, w) || listed(DOES, w));
    told.is_some_and(|w| listed(CHECK_WORDS, w))
}

/// Whether an action is known to check nothing. Any other one could, and so could the workflows and
/// the actions of the repo itself.
pub(crate) fn action_is_no_check(uses: &str) -> bool {
    const KNOWN: &str = "\
        actions/cache/restore actions/cache/save actions/upload-artifact/merge actions/create-release \
        actions/upload-release-asset actions/deploy-pages actions/upload-pages-artifact \
        actions/configure-pages actions/labeler actions/stale actions/attest-build-provenance \
        actions/create-github-app-token actions-rs/toolchain softprops/action-gh-release \
        ncipollo/release-action pypa/gh-action-pypi-publish docker/login-action \
        docker/metadata-action codecov/codecov-action coverallsapp/github-action \
        peaceiris/actions-gh-pages jamesives/github-pages-deploy-action \
        slackapi/slack-github-action 8398a7/action-slack rtcamp/action-slack-notify \
        peter-evans/create-pull-request peter-evans/create-or-update-comment \
        peter-evans/find-comment aws-actions/configure-aws-credentials \
        aws-actions/amazon-ecr-login google-github-actions/auth azure/login \
        googleapis/release-please-action sigstore/cosign-installer taiki-e/install-action \
        mozilla-actions/sccache-action jdx/mise-action cachix/install-nix-action \
        determinatesystems/nix-installer-action step-security/harden-runner";
    let name = uses.split('@').next().unwrap_or(uses).to_ascii_lowercase();
    listed(KNOWN, &name)
}

pub(crate) fn listed(list: &str, word: &str) -> bool {
    list.split_whitespace().any(|w| w == word)
}

pub(crate) fn has(name: &str, list: &str) -> bool {
    words_of(name).iter().any(|w| listed(list, w))
}

/// Whether the name of a job says that it publishes or deploys.
pub(crate) fn names_a_release(name: &str) -> bool {
    has(name, PUBLISH_WORDS)
}

/// Whether the name of a job says that it checks something.
pub(crate) fn names_a_check(name: &str) -> bool {
    has(name, CHECK_WORDS)
}

/// An error for a word that says that something is published or installed.
fn harmful(text: &str) -> Result<(), Why> {
    let lower = text.to_ascii_lowercase();
    if PUBLISH_PARTS.iter().any(|part| lower.contains(part)) || has(text, HARMFUL_WORDS) {
        Err(Why::Publishes)
    } else if lower.contains("install") || lower.contains("copy-bins") {
        Err(Why::Installs)
    } else {
        Ok(())
    }
}

/// Whether every word is known, also if none of them names a check: `py312`.
fn plain_name(name: &str) -> Result<(), Why> {
    harmful(name)?;
    let known = |w: &String| {
        let stem = w.trim_end_matches(|c: char| c.is_ascii_digit());
        stem.is_empty() || listed(CHECK_WORDS, w) || listed(PLAIN_WORDS, stem)
    };
    match name.is_ascii() && !name.contains('$') && words_of(name).iter().all(known) {
        true => Ok(()),
        false => Err(Why::Unclear),
    }
}

/// The rule for the name of a script or task: every word is known, and one names a check.
fn named(name: &str) -> Result<(), Why> {
    plain_name(name)?;
    match has(name, CHECK_WORDS) {
        true => Ok(()),
        false => Err(Why::Unclear),
    }
}

/// The rule for the name of a script that is started. When the caller reads the script, only a name
/// that says what harm it does counts.
fn called(name: &str, step: Step) -> Result<(), Why> {
    if !step.read {
        return named(name);
    }
    harmful(name)?;
    match name.contains('$') {
        true => Err(Why::Unclear),
        false => Ok(()),
    }
}

/// Each of these has to name a check, and there has to be one.
fn every(names: &[&str], step: Step) -> Result<(), Why> {
    if names.is_empty() {
        return Err(Why::Unclear);
    }
    names.iter().try_for_each(|n| called(n, step))
}

/// The programs whose tasks the caller of [`command`] reads.
const READ: &str = "make gmake just task turbo lerna composer deno mise lefthook";

/// Whether a path stays in the repo, seen from `depth` folders below its root.
fn inside(path: &str, mut depth: i32) -> Result<(), Why> {
    let climbs = path.split(['/', '\\']).any(|part| {
        match part {
            "" | "." => {}
            ".." => depth -= 1,
            _ => depth += 1,
        }
        depth < 0
    });
    let home = path.starts_with("$HOME") || path.starts_with("${HOME");
    if path == "/dev/null" {
        Ok(())
    } else if climbs || home || path.starts_with(['/', '~', '\\']) || drive(path) {
        Err(Why::Outside)
    } else if path.contains('$') {
        Err(Why::Unclear)
    } else {
        Ok(())
    }
}

/// `C:\` or `C:/`
fn drive(path: &str) -> bool {
    matches!(path.as_bytes(), [letter, b':', b'/' | b'\\', ..] if letter.is_ascii_alphabetic())
}

/// The same for every path in an argument: `-o/x`, `--out=/x`, `a:/x`, `'w /x'`.
fn paths(argument: &str, depth: i32) -> Result<(), Why> {
    let apart = |c: char| c.is_whitespace() || "=,;\"'()[]{}|<>@".contains(c);
    let mut end = 0;
    for piece in argument.split(apart) {
        let start = end;
        end = start + piece.len();
        let before = argument[..start].chars().next_back();
        end += argument[end..].chars().next().map_or(0, char::len_utf8);
        // `{src,test}/**/*.ts` starts in `src`.
        let piece = match before {
            Some('}') => piece.trim_start_matches('/'),
            _ => piece,
        };
        // An address is no path, but `file:///x` is.
        if piece.contains("://") && !piece.starts_with("file:") {
            continue;
        }
        if drive(piece) {
            return Err(Why::Outside);
        }
        for path in piece.split(':') {
            let attached = path
                .strip_prefix('-')
                .and_then(|p| p.strip_prefix(|c: char| c.is_ascii_alphabetic()))
                .filter(|p| p.starts_with(['/', '~', '.', '\\']));
            inside(attached.unwrap_or(path), depth)?;
        }
    }
    Ok(())
}

/// The rule for the arguments of every known command.
fn arguments(name: &str, args: &[&str], step: Step) -> Result<(), Why> {
    if rewrites(name, args).is_some() {
        return Err(Why::Rewrites);
    }
    let first = args.iter().position(|a| !a.starts_with('-'));
    // Found last, so that a more telling reason comes first.
    let mut unknown = false;
    for (i, arg) in args.iter().enumerate() {
        // What `sed` does with its first argument was read in `only_prints`.
        if name == "sed" && first == Some(i) {
            continue;
        }
        // `//web:test` is a target of Bazel, and `cmake ..` only reads that folder.
        let no_path = (name.starts_with("bazel") && arg.starts_with("//"))
            || (name == "cmake" && *arg == "..");
        let before = i.checked_sub(1).map(|i| args[i]);
        // How many jobs: `make -j$(nproc)`
        let jobs = *arg == "-j$()" || (*arg == "$()" && before == Some("-j"));
        let jobs = jobs && listed(TASK_RUNNERS, name);
        if !no_path && !jobs {
            paths(arg, step.depth)?;
        }
        if arg.contains('$') && !jobs {
            return Err(Why::Unclear);
        }
        option(arg)?;
        if !known_option(name, arg) {
            unknown = true;
        }
        let is_first = first == Some(i);
        if is_first && ["watch", "serve"].contains(arg) {
            return Err(Why::Unclear);
        }
        let release = |value: &str| {
            ["release", "relwithdebinfo", "minsizerel"]
                .contains(&value.to_ascii_lowercase().as_str())
        };
        let excused = match name {
            // A build with optimizations.
            "cargo" if ["--release", "--profile=release"].contains(arg) => true,
            "cargo" if *arg == "release" && before == Some("--profile") => true,
            "dotnet" | "swift" if arg.eq_ignore_ascii_case("release") => {
                matches!(before, Some("-c" | "--configuration"))
            }
            "dotnet" => arg.eq_ignore_ascii_case("--configuration=release"),
            // Django looks at its settings.
            "manage.py" => *arg == "--deploy",
            "cmake" | "ctest" => match arg.strip_prefix("-DCMAKE_BUILD_TYPE=") {
                Some(kind) => release(kind),
                None => release(arg) && matches!(before, Some("--config" | "-C")),
            },
            // It only reads the chart, whose folder is often called `deploy`.
            "helm" => !arg.starts_with('-'),
            // Its own rule has allowed it.
            _ => is_first && listed(PACKAGE_MANAGERS, name),
        };
        let excused = excused || (is_first && name == "cargo");
        if !excused {
            harmful(arg)?;
        }
    }
    places(name, args)?;
    odd_options(name, args)?;
    values_that_load(name, args)?;
    results(name, args)?;
    match unknown {
        true => Err(Why::Unclear),
        false => Ok(()),
    }
}

/// Options that start another program, send something or don't end.
fn option(arg: &str) -> Result<(), Why> {
    let Some(name) = arg.strip_prefix('-') else {
        return Ok(());
    };
    let name = name.split('=').next().unwrap_or(name);
    let name = name.trim_start_matches('-').to_ascii_lowercase();
    const STARTS: [&str; 11] = [
        "-cmd",
        "onsuccess",
        "onfailure",
        "exec",
        "globalsetup",
        "eval",
        "vettool",
        "renderer",
        "run_under",
        "wrapper",
        "script-shell",
    ];
    if ["record", "scan"].contains(&name.as_str()) {
        Err(Why::Publishes)
    } else if name == "global" || name == "system" {
        Err(Why::Installs)
    } else if STARTS.iter().any(|o| name.contains(o))
        || name.ends_with("command")
        || name.ends_with("program")
        || ["open", "override"].contains(&name.as_str())
        || name.starts_with("serve")
        || (name.contains("watch") && !name.starts_with("no-") && !arg.ends_with("=false"))
    {
        Err(Why::Unclear)
    } else {
        Ok(())
    }
}

/// Options that only change what a check looks at, how fast it is or what it prints. Any other one
/// could start a program, send something or write somewhere, so it makes the step remote.
const OPTIONS: &str = "\
    affected against all all-extras all-features all-files all-groups all-targets allow-all \
    allow-dirty allow-read audit audit-level auto-servernum b backend bail base benches bin bins \
    branches browser build build-tests cache check check-formatted check-only checkstyle ci clean \
    color colors compiler-options concurrency config config-file config-settings configuration \
    configfile coverage cov cov-branch cov-config cov-fail-under cov-report coverageReporters \
    count cover covermode coverpkg coverprofile cover-profile cpu cpus daemon debug depth \
    deny-warnings detect-leaks detectOpenHandles diff dir directory disable-warnings \
    display-warnings doc document-private-items doctest doctest-modules dry-run durations \
    each-feature engine-strict error-exitcode error-on-warnings eslint-config examples exclude \
    exclude-task excludes exit exit-code exit-first exit-non-zero-on-fix expand fix-dry-run explain ext \
    extensions extra extras fail-fast fail-level fail-on fail-on-warning fail-under failed \
    failfast failfast-skip fatal-infos fatal-warnings feature-powerset features file files filter \
    find-links flake8 follow-imports forbid-only force-exclude forceExit forked form format \
    formatter frozen frozen-lockfile full-trace fullyParallel function get group groups hash head \
    headed headless help hidden hidden-only hoist html hygiene if-present ignore ignore-exit-code \
    ignore-missing-imports ignore-path ignore-pattern ignore-rust-version ignore-scripts \
    ignore-submodules ignore-unknown ignored immutable immutable-cache import-mode \
    include include-ignored info inline init-hidden install-links interaction isolate isolated \
    isolatedModules jobs json jsx junit-xml junitxml jvm keep-going keep-runtime-typing \
    keepalive keyword label language legacy-peer-deps level lib line-length lines list \
    list-different locked lockfile log log-cli-level log-level loglevel mapping maintenance \
    manifest-path marker max-diff-size max-failures max-line-length max-old-space-size \
    max-warnings max-workers maxfail maxWorkers maxworkers memory merge-reports message-format \
    message-style minimum-coverage minimum-level minify mode modules-only name name-only \
    name-status namespace-packages native nightly nocapture node noEmit noemit \
    non-interactive offline only only-changed only-group only-show-errors optimize-autoloader \
    options out-dir outdir outDir outfile outFile outputFile output output-document output-file \
    output-format output-on-failure package packages parallel parallelism passWithNoTests path \
    pedantic platform plain pool porcelain prefer-dist prefer-offline pretty preset \
    preserve-symlinks prettier printWidth problem-matcher processes production profile progress \
    project projects property python python-version quick quiet quiet-warnings race raise random \
    randomize-ordering range recursive report report-unused-disable-directives reporter \
    reporters reporter-options require-hashes rerun-tasks resolve retries root rootDir rule \
    rulesdir runInBand runinband runTestsByPath run-ignored schema select seed severity shard \
    short shortstat show-capture show-deps show-error-codes show-error-context show-trace \
    shuffle silent since single-run single-threaded skip skip-existing skip-files skip-string-normalization \
    slow slowest sort source sources spec stacktrace stage stat staged statistics strict strict-config \
    strict-markers strict-peer-dependencies summary suite tag tags target target-dir target-version targets task \
    tb test test-dir test-threads testNamePattern testPathPattern tests testsuite testTimeout \
    threads threshold time timeout timing timings trace transfer-progress triple \
    tsconfig type typecheck ui-tests unit untracked-files use-system-libs utc \
    verbose verbosity verify verify-no-changes version vm warn-unused-ignores \
    warning-mode warnings warnings-as-errors watch watchman with without workers workspace workspaces \
    yes scan emptyOutDir basetemp noinput noinspection debug-mode exact \
    nologo restore logger settings blame no-restore vv vvv rf ra cc sS x86 ast unshallow \
    first-parent oneline abbrev abbrev-ref show-toplevel cached others max-count merge-base \
    exit-zero max-complexity max-doc-length extend-ignore extend-select extend-exclude \
    changed changed-since findRelatedTests ci-build-id spec-pattern no-daemon stats \
    deps prefix show-source p1 list-tests list-files compact-output glob matrix os arch stdin \
    stdin-filename relative-path fast tests-only \
    default-features dev omit pager watchAll show-diff-on-failure dist coverage-text coverage-html \
    coverage-clover memory-limit collect enable-code-coverage test_output set-exit-if-changed \
    batch-mode cache-dir cache-location from to check-only test unified";

/// Whether an option is known. Letters are judged in [`odd_options`], and so is what they mean.
fn known_option(name: &str, arg: &str) -> bool {
    let Some(option) = arg.strip_prefix('-') else {
        return true;
    };
    // `--collect:"XPlat Code Coverage"`
    let option = option.split(['=', ':']).next().unwrap_or(option);
    let Some(long) = option.strip_prefix('-') else {
        // `-race` of Go, or letters: `-Bq`, `-j4`, `-Dname`.
        let letters = option.chars().take(1).all(|c| c.is_ascii_alphanumeric());
        return letters
            && (option.len() <= 3
                || listed(OPTIONS, option)
                || option.starts_with(['D', 'P', 'p', 'I', 'W', 'X', 'j', 'm', 'n', 'T'])
                || option.contains(':')
                || name == "find");
    };
    // `--`, and `--no-emit`
    let positive = long.strip_prefix("no-").unwrap_or(long);
    let configures = name.ends_with("configure") || name == "cmake";
    // Only in these programs is it harmless.
    let own = match name {
        "manage.py" => long == "deploy",
        "cargo" => long == "release",
        "mvn" | "mvnw" => long == "update-snapshots",
        _ => false,
    };
    long.is_empty()
        || own
        || listed(OPTIONS, positive)
        || listed(OPTIONS, long)
        || (configures
            && ["enable-", "disable-", "with-"]
                .iter()
                .any(|p| long.starts_with(p)))
}

/// Options of single programs that start something, send something, don't end or delete files.
fn odd_options(name: &str, args: &[&str]) -> Result<(), Why> {
    let starts = |options: &[&str]| {
        args.iter()
            .any(|a| options.iter().any(|o| a.starts_with(o)))
    };
    let bad = match name {
        "tox" => starts(&["-x", "--override"]),
        "cargo" => starts(&["--config"]),
        "ctest" => starts(&[
            "-D",
            "-S",
            "-M",
            "-T",
            "--dashboard",
            "--script",
            "--test-model",
            "--test-action",
        ]),
        "cmake" => args.iter().any(|a| a.starts_with("-C")),
        "bazel" | "bazelisk" => starts(&["--bes", "--remote", "--config=remote"]),
        "knip" => starts(&["--fix", "--allow-remove"]),
        "go" => starts(&["-fuzz=", "--fuzz="]) && !starts(&["-fuzztime", "--fuzztime"]),
        "karma" => !starts(&["--single-run"]),
        "uniq" => plain(args, &["-f", "-s", "-w"]).len() > 1,
        "python" | "python3" | "py" => starts(&["--clear", "--upgrade"]),
        "uv" => starts(&["--clear"]),
        "playwright" => starts(&["--debug", "--ui"]),
        "pytest" => {
            let known = |p: &&str| {
                p.starts_with("no:") || listed("xdist randomly pytester asyncio pytest_cov", p)
            };
            starts(&["-f", "--looponfail"]) || !values(args, "-p", &[]).iter().all(known)
        }
        name if name.starts_with("gradle") => {
            starts(&["-I", "--init-script", "-c", "--settings-file"])
        }
        "make" | "gmake" | "just" | "ninja" => {
            let file = |f: &&str| {
                let base = f.rsplit('/').next().unwrap_or(f).to_ascii_lowercase();
                ["makefile", "gnumakefile", "justfile", "build.ninja"].contains(&base.as_str())
                    || named(base.trim_end_matches(".mk")).is_ok()
            };
            !values(args, "-f", &["--file", "--justfile"])
                .iter()
                .all(file)
        }
        "git" => starts(&["-O", "--open-files", "--output", "--ext-diff", "--textconv"]),
        _ => false,
    };
    // Goes on until somebody stops it. In a package manager it names a workspace.
    let bundler = ["rollup", "webpack", "tsup", "tsc", "esbuild"].contains(&name);
    let letters =
        |a: &&str| *a == "-w" || (bundler && a.len() == 3 && a.starts_with('-') && a.contains('w'));
    let waits = args.iter().any(letters)
        && (listed(CHECK_TOOLS, name) || listed(SUBCOMMANDS, name))
        && !["shfmt", "gofmt", "gofumpt", "goimports", "typos"].contains(&name);
    match bad || waits {
        true => Err(Why::Unclear),
        false => Ok(()),
    }
}

/// An error for an option that writes to something that doesn't look like a result. Such a file or
/// folder can be the user's own: `--outDir .`, `-o .env`.
fn results(name: &str, args: &[&str]) -> Result<(), Why> {
    const RESULTS: &str = "\
        dist build out output outputs coverage cov target report reports result results tmp temp \
        public www site bin junit artifacts bundle cache next storybook static log logs venv \
        turbo cover profile sarif";
    for (i, arg) in args.iter().enumerate() {
        let (option, value) = match arg.split_once('=') {
            Some((option, value)) => (option, Some(value)),
            None => (*arg, args.get(i + 1).copied()),
        };
        let lower = option.trim_start_matches('-').to_ascii_lowercase();
        let named = [
            "basetemp",
            "emptyoutdir",
            "junitxml",
            "junit-xml",
            "coverprofile",
            "cover-profile",
            "coverage-html",
            "coverage-clover",
            "cov-report",
            "cache-dir",
            "cache-location",
        ];
        // `-o` has another meaning in these: `pytest -o key=value`, `jest -o`.
        let letter_o = option == "-o" && !["jest", "pytest", "vitest"].contains(&name);
        let sorts = name == "sort" && !option.starts_with("--") && option.ends_with('o');
        let letter_d = option == "-d" && ["tsup", "coverage", "rollup"].contains(&name);
        let out =
            lower.starts_with("out") && !lower.ends_with("format") && lower != "output-on-failure";
        let writes = option.starts_with('-')
            && (out || named.contains(&lower.as_str()) || letter_o || sorts || letter_d);
        // `--cov-report=xml:coverage.xml`
        let value = match (lower.as_str(), value) {
            ("cov-report", Some(value)) => value
                .split_once(':')
                .filter(|(kind, _)| !kind.starts_with("term"))
                .map(|(_, file)| file),
            (_, value) => value,
        };
        if name == "pytest" && option == "-o" && value.is_some_and(|v| v.contains("addopts")) {
            return Err(Why::Unclear);
        }
        let Some(value) = value.filter(|v| writes && !v.starts_with('-')) else {
            continue;
        };
        // `--output json`
        let format = !value.contains(['/', '.']) && lower == "output";
        let first = value
            .trim_start_matches("./")
            .split('/')
            .next()
            .unwrap_or("");
        if value == "/dev/null" {
            continue;
        }
        let looks_good = has(value, RESULTS) || has(first, CHECK_WORDS) || first.contains("cache");
        if !format && (!looks_good || first.starts_with(".env")) {
            return Err(Why::Unclear);
        }
    }
    Ok(())
}

/// An error for an option that makes the program load a file or start another program.
fn values_that_load(name: &str, args: &[&str]) -> Result<(), Why> {
    let mut long = vec![
        "--browser",
        "--formatter",
        "--reporter",
        "--reporters",
        "--require",
    ];
    // `eslint -f ./x.js`, `mocha -r ./x.js`
    let letters: &[&str] = match name {
        "eslint" | "stylelint" | "rubocop" => &["-f"],
        "mocha" | "rspec" | "node" | "nyc" | "c8" => &["-r"],
        _ => &[],
    };
    if name == "gradlew" {
        long.clear();
    }
    let mut found = values(args, "\0", &long);
    for letter in letters {
        found.extend(values(args, letter, &[]));
    }
    let file = |v: &&str| {
        v.starts_with('.')
            || v.rsplit_once('.')
                .is_some_and(|(_, end)| listed("js cjs mjs ts rb exe sh", end))
    };
    match found.iter().any(file) {
        true => Err(Why::Unclear),
        false => Ok(()),
    }
}

/// The words that are no options. An option in `valued` takes the word after it along.
fn plain<'a>(args: &[&'a str], valued: &[&str]) -> Vec<&'a str> {
    let mut out = vec![];
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        if valued.contains(arg) {
            args.next();
        } else if !arg.starts_with('-') {
            out.push(*arg);
        }
    }
    out
}

/// The first word that is no option, and what follows it.
fn split<'a, 'b>(args: &'a [&'b str], valued: &[&str]) -> Option<(&'b str, &'a [&'b str])> {
    rest_from(args, valued).map(|rest| (rest[0], &rest[1..]))
}

/// The arguments from the first word on that is no option.
fn rest_from<'a, 'b>(args: &'a [&'b str], valued: &[&str]) -> Option<&'a [&'b str]> {
    let mut i = 0;
    while i < args.len() {
        if valued.contains(&args[i]) {
            i += 2;
        } else if args[i].starts_with('-') {
            i += 1;
        } else {
            return Some(&args[i..]);
        }
    }
    None
}

/// The values of an option: `-e a,b`, `-ea`, `--env a`, `--env=a`.
fn values<'a>(args: &[&'a str], short: &str, long: &[&str]) -> Vec<&'a str> {
    let mut out = vec![];
    for (i, arg) in args.iter().enumerate() {
        if *arg == short || long.contains(arg) {
            out.extend(args.get(i + 1));
        } else if let Some((option, value)) = arg.split_once('=')
            && long.contains(&option)
        {
            out.push(value);
        } else if !arg.starts_with("--")
            && let Some(value) = arg.strip_prefix(short)
        {
            out.push(value);
        }
    }
    out.iter().flat_map(|v| v.split(',')).collect()
}

/// The rule for one command of the shell.
fn run(words: &[&str], step: Step) -> Result<(), Why> {
    let words = strip_keywords(words)?;
    match words {
        [] => Ok(()),
        // The programs get these variables, so their values have to be there.
        ["export" | "local" | "readonly" | "declare", set @ ..] => {
            set.iter().try_for_each(|word| match assignment(word) {
                Some((name, value)) => variable(name, value),
                None => Err(Why::Unclear),
            })
        }
        ["set", flags @ ..]
            if flags
                .iter()
                .any(|f| *f == "allexport" || (f.starts_with('-') && f.contains('a'))) =>
        {
            Err(Why::Unclear)
        }
        [program, "--version" | "-V"] if !program.contains('/') => Ok(()),
        ["tail", args @ ..] if args.iter().any(|a| ["-f", "-F", "--follow"].contains(a)) => {
            Err(Why::Unclear)
        }
        ["date", args @ ..]
            if args
                .iter()
                .any(|a| a.starts_with("-s") || a.starts_with("--set")) =>
        {
            Err(Why::Settings)
        }
        ["sleep", time, ..] if !time.starts_with(|c: char| c.is_ascii_digit()) => Err(Why::Unclear),
        [name, ..] if listed(HARMLESS, name) => Ok(()),
        words => tool(words, step),
    }
}

/// The rule for a program that is no part of the shell. What `npx test` runs isn't `test`.
fn tool(words: &[&str], step: Step) -> Result<(), Why> {
    look(words, step).map_err(|no| match no {
        No::Unknown(why) | No::Rule(why) => why,
    })
}

/// Why a program doesn't run here.
enum No {
    /// No rule knows the program. It may be a script of the project with that name.
    Unknown(Why),
    /// Its own rule says so. That is final: nothing may look for a second opinion.
    Rule(Why),
}

fn look(words: &[&str], step: Step) -> Result<(), No> {
    let [program, args @ ..] = words else {
        return Err(No::Unknown(Why::Unclear));
    };
    let step = Step {
        deep: step.deep + 1,
        ..step
    };
    if step.deep > MOST_DEEP {
        return Err(No::Rule(Why::Unclear));
    }
    let name = tool_name(program);
    let mut unknown = false;
    let own = known(program, name, args, step, &mut unknown).map_err(|why| match unknown {
        true => No::Unknown(why),
        false => No::Rule(why),
    })?;
    arguments(name, &args[..own], step).map_err(No::Rule)
}

/// A program, or if no rule knows it, a script of the project: `uv run pytest`, `yarn lint`.
fn tool_or_script(words: &[&str], step: Step) -> Result<(), Why> {
    match look(words, step) {
        Ok(()) => Ok(()),
        Err(No::Rule(why)) => Err(why),
        Err(No::Unknown(_)) => {
            named(words[0])?;
            script_arguments(&words[1..])?;
            arguments(words[0], &words[1..], step)
        }
    }
}

/// Options whose value is no name of a task.
const VALUED: &[&str] = &[
    "--reporter",
    "--reporters",
    "--testNamePattern",
    "-t",
    "--grep",
    "-g",
    "--maxWorkers",
    "--project",
    "--shard",
    "--browser",
    "--config",
    "-c",
    "--dist",
    "--tb",
    "-k",
    "-m",
    "-n",
    "--filter",
    "--format",
];

/// What a script of the project gets: options, files and folders, and words that are all known.
fn script_arguments(args: &[&str]) -> Result<(), Why> {
    if args.contains(&"-u") {
        return Err(Why::Rewrites);
    }
    let file = |a: &str| a.contains(['/', '.']) && !a.contains(':');
    plain(args, VALUED)
        .iter()
        .filter(|a| !file(a))
        .try_for_each(|a| plain_name(a))
}

/// `eslint` of `./node_modules/.bin/eslint`, and `gradlew` of `./gradlew.bat`. Another program with
/// a folder in front is a script of the repo, and keeps it.
pub(crate) fn tool_name(program: &str) -> &str {
    let base = program.rsplit('/').next().unwrap_or(program);
    let base = [".exe", ".cmd", ".bat"]
        .iter()
        .find_map(|end| base.strip_suffix(end))
        .unwrap_or(base);
    let wrapper = [
        "./gradlew",
        "./mvnw",
        "bin/rails",
        "bin/rake",
        "./bin/rails",
    ]
    .iter()
    .any(|w| program == *w || program.strip_suffix(".bat") == Some(w));
    let installed = [
        "node_modules/.bin/",
        "./node_modules/.bin/",
        "vendor/bin/",
        "./vendor/bin/",
    ]
    .iter()
    .any(|dir| program.strip_prefix(dir) == Some(base));
    // What Rails puts there starts the tool.
    let binstub = [program.strip_prefix("bin/"), program.strip_prefix("./bin/")]
        .contains(&Some(base))
        && ["rubocop", "brakeman", "rspec", "erblint", "bundler-audit"].contains(&base);
    if !program.contains('/') || wrapper || installed || binstub {
        base
    } else {
        program
    }
}

/// The rule for each program. `Ok` has how many of the arguments are its own. The others belong to
/// a program that it runs, and are judged already.
fn known(
    program: &str,
    name: &str,
    args: &[&str],
    step: Step,
    unknown: &mut bool,
) -> Result<usize, Why> {
    let all = args.len();
    let first = plain(args, &[]).first().copied().unwrap_or("");
    let script = |path: &str, args: &[&str]| owned(path, args, step).map(|()| all);
    let inner = |rest: Option<&[&str]>| match rest {
        Some(rest) => tool(rest, step).map(|()| all - rest.len()),
        None => Err(Why::Unclear),
    };
    let when = |good: bool, why: Why| if good { Ok(all) } else { Err(why) };
    if step.read
        && let Some(own) = known_inside(name, args, step)?
    {
        return Ok(own);
    }
    match name {
        // Programs that run another one.
        "env" => {
            let set = args.iter().take_while(|a| assignment(a).is_some()).count();
            run(args, step).map(|()| set)
        }
        "command" => match args {
            // Only looks for a program.
            ["-v" | "-V", ..] => Ok(0),
            _ => inner(Some(args)),
        },
        "timeout" => {
            let valued = ["-k", "-s", "--signal", "--kill-after"];
            inner(rest_from(args, &valued).map(|rest| &rest[1..]))
        }
        "xvfb-run" => inner(rest_from(args, &[])),
        "npx" | "bunx" | "pnpx" | "uvx" => package(args, step),
        "c8" | "nyc" => {
            let valued = ["-r", "--reporter", "-x", "--exclude", "-n", "--include"];
            match rest_from(args, &valued) {
                None | Some(["report" | "check-coverage" | "merge", ..]) => Ok(all),
                rest => inner(rest),
            }
        }
        "coverage" => match args {
            // Prints its help. As `yarn coverage` it is a script of the project.
            [] => Ok(0),
            ["run", rest @ ..] => {
                let start = rest.iter().position(|a| *a == "-m" || !a.starts_with('-'));
                let start = start.ok_or(Why::Unclear)?;
                tool(&[&["python"], &rest[start..]].concat(), step)?;
                Ok(1 + start)
            }
            [
                "report" | "xml" | "html" | "json" | "lcov" | "combine" | "erase",
                ..,
            ] => Ok(all),
            _ => Err(Why::Unclear),
        },
        "tox" | "nox" => {
            let commands = ["", "run", "r", "p", "run-parallel"];
            let valued = ["-e", "-s", "--session", "--sessions", "-p", "-c", "-f"];
            let command = plain(args, &valued).first().copied().unwrap_or("");
            let mut names = values(args, "-e", &["--env"]);
            names.extend(values(args, "-s", &["--session", "--sessions"]));
            names.extend(values(args, "-t", &["--tags"]));
            names.iter().try_for_each(|n| plain_name(n))?;
            if let Some(end) = args.iter().position(|a| *a == "--") {
                script_arguments(&args[end + 1..])?;
            }
            when(commands.contains(&command), Why::Unclear)
        }
        // Only for tools whose arguments can't change what they do.
        "xargs" => match rest_from(args, &["-n", "-P", "-I", "-L", "-d"]) {
            Some([tool, ..]) if listed(CHECK_TOOLS, tool) => Ok(all),
            Some(rest) => Err(tool(rest, step).err().unwrap_or(Why::Unclear)),
            None => Err(Why::Unclear),
        },

        "npm" | "pnpm" | "yarn" | "bun" => js_packages(name, args, step),
        "python" | "python3" | "py" => {
            let mut rest = args;
            loop {
                rest = match rest {
                    ["-u" | "-B" | "-I" | "-b" | "-bb", rest @ ..] => rest,
                    ["-W" | "-X", _, rest @ ..] => rest,
                    [warnings, rest @ ..] if warnings.starts_with("-W") => rest,
                    _ => break,
                };
            }
            match rest {
                ["-m", "venv" | "virtualenv" | "build", ..] => Ok(all),
                ["-m", module @ ..] => inner(Some(module)),
                ["manage.py" | "./manage.py", rest @ ..] => {
                    let good = matches!(rest, ["test" | "check", ..])
                        || matches!(rest, ["makemigrations", "--check", ..]);
                    arguments("manage.py", rest, step)?;
                    when(good, Why::Unclear).map(|_| all - rest.len())
                }
                [path, rest @ ..] if !path.starts_with('-') => script(path, rest),
                _ => Err(Why::Unclear),
            }
        }
        "pip" | "pip3" => match first {
            "check" | "list" | "freeze" | "show" => Ok(all),
            "install" | "uninstall" => Err(Why::Installs),
            _ => Err(Why::Unclear),
        },
        "uv" => match split(args, &["--directory", "--project"]) {
            Some(("sync" | "lock" | "venv" | "build", _)) => Ok(all),
            Some(("run", rest)) => {
                let valued = [
                    "--with",
                    "--extra",
                    "--group",
                    "--python",
                    "-p",
                    "--only-group",
                    "--package",
                ];
                in_project(rest, &valued, step).map(|own| all - rest.len() + own)
            }
            Some(("tool", ["run", rest @ ..])) => {
                package(rest, step).map(|own| all - rest.len() + own)
            }
            Some(("pip" | "tool" | "python", _)) => Err(Why::Installs),
            Some(("publish", _)) => Err(Why::Publishes),
            _ => Err(Why::Unclear),
        },
        "hatch" if first == "run" => match split(args, &[]) {
            // `hatch run +py=3.12 test:cov`
            Some((_, rest)) => {
                let start = rest.iter().position(|a| !a.starts_with('+'));
                let start = start.ok_or(Why::Unclear)?;
                named(rest[start])?;
                script_arguments(&rest[start + 1..]).map(|()| all)
            }
            None => Err(Why::Unclear),
        },
        "poetry" | "pdm" | "pipenv" | "rye" if matches!(first, "run" | "install" | "sync") => {
            match split(args, &[]) {
                Some(("run", rest)) => {
                    in_project(rest, &[], step).map(|own| all - rest.len() + own)
                }
                // Into an environment of the project, and only what the project names.
                Some((_, rest)) => {
                    let valued = [
                        "-G",
                        "--group",
                        "--with",
                        "--without",
                        "--only",
                        "-E",
                        "--extras",
                        "-r",
                        "--python",
                        "-p",
                    ];
                    let global = rest
                        .iter()
                        .any(|a| ["-g", "--global", "--system"].contains(a));
                    match (global, plain(rest, &valued).is_empty()) {
                        (true, _) => Err(Why::Installs),
                        (false, good) => when(good, Why::Unclear),
                    }
                }
                None => Err(Why::Unclear),
            }
        }
        "bundle" => match args {
            ["exec" | "exe" | "ex" | "e", rest @ ..] => inner(Some(rest)),
            ["check", ..] => Ok(all),
            _ if first == "install" || args.is_empty() => Err(Why::Installs),
            _ => Err(Why::Unclear),
        },
        "gem" => match first {
            "install" | "update" | "uninstall" => Err(Why::Installs),
            "push" | "yank" => Err(Why::Publishes),
            _ => Err(Why::Unclear),
        },

        "cargo" => match args {
            [toolchain, rest @ ..] if toolchain.starts_with('+') => {
                cargo(rest, step)?;
                arguments(name, rest, step).map(|()| 1)
            }
            args => cargo(args, step).map(|()| all),
        },
        "go" => match args {
            ["test" | "vet" | "build" | "fmt" | "list" | "version", ..] => Ok(all),
            ["mod", "verify" | "tidy" | "download" | "graph", ..] => Ok(all),
            // It rewrites files, which is a check if the next command compares them.
            ["generate", ..] => when(step.compares, Why::Unclear),
            ["env", rest @ ..] => when(
                !rest.iter().any(|a| ["-w", "-u"].contains(a)),
                Why::Settings,
            ),
            ["install", ..] => Err(Why::Installs),
            ["run", path, rest @ ..] if !path.starts_with('-') => match path.split_once('@') {
                Some((path, _)) => {
                    let base = path.rsplit('/').next().unwrap_or(path);
                    tool(&[&[base], rest].concat(), step).map(|()| 1)
                }
                None => script(path, rest),
            },
            ["tool", rest @ ..] => inner(Some(rest)),
            _ => Err(Why::Unclear),
        },
        "node" | "tsx" | "ts-node" => match args {
            ["--test" | "--check" | "-c", ..] => Ok(all),
            [path, rest @ ..] if !path.starts_with('-') => script(path, rest),
            _ => Err(Why::Unclear),
        },
        "php" => match args {
            ["-l", ..] => Ok(all),
            [
                "artisan" | "vendor/bin/phpunit" | "vendor/bin/phpstan" | "vendor/bin/pest",
                ..,
            ] => inner(Some(args)),
            [path, rest @ ..] if !path.starts_with('-') => script(path, rest),
            _ => Err(Why::Unclear),
        },
        "ruby" => {
            // `-Itest` only says where files are found.
            let start = args.iter().position(|a| !a.starts_with("-I"));
            match &args[start.unwrap_or(all)..] {
                [path, rest @ ..] if !path.starts_with('-') => script(path, rest),
                _ => Err(Why::Unclear),
            }
        }
        "bash" | "sh" | "zsh" | "dash" => {
            let flags = args
                .iter()
                .take_while(|a| a.starts_with('-') && !a.starts_with("--"));
            // Reads the script and doesn't run it.
            if flags.clone().any(|a| *a == "-n") {
                return Ok(all);
            }
            if flags.clone().any(|a| a.contains('c')) {
                return Err(Why::Unclear);
            }
            match split(args, &["-o", "-eo", "-euo", "-exo", "-euxo"]) {
                Some((path, rest)) if path != "$()" => script(path, rest),
                // `curl ... | sh`
                _ => Err(Why::Installs),
            }
        }
        "source" | "." => when(first.ends_with("/activate"), Why::Unclear),
        "./configure" => Ok(all),

        "git" => git(args).map(|()| all),
        "react-scripts" => when(["test", "build"].contains(&first), Why::Unclear),
        // `push` changes the tables of a database.
        "drizzle-kit" => Err(Why::Unclear),
        // Starts stand-ins on this computer, and then the command behind it.
        "firebase" if ["emulators:exec", "emulators:start"].contains(&first) => Err(Why::Unclear),
        "docker" | "podman" => match first {
            "push" | "login" => Err(Why::Publishes),
            _ if args.iter().any(|a| a.starts_with("--push")) => Err(Why::Publishes),
            _ => Err(Why::Unclear),
        },
        "terraform" | "tofu" | "terragrunt" => match first {
            "fmt" | "validate" | "version" => Ok(all),
            "init" if args.contains(&"-backend=false") => Ok(all),
            "init" | "plan" | "show" | "output" => Err(Why::Unclear),
            _ => Err(Why::Publishes),
        },
        "helm" => when(
            ["lint", "template", "version"].contains(&first),
            Why::Publishes,
        ),
        "gh" => match plain(args, &["-R", "--repo"]).as_slice() {
            // `gh signoff` marks the commit as checked.
            ["release" | "signoff", ..]
            | [
                _,
                "create" | "comment" | "merge" | "close" | "edit" | "review" | "run",
                ..,
            ] => Err(Why::Publishes),
            _ => Err(Why::Unclear),
        },
        "curl" | "wget" => {
            let sends = args.iter().any(|a| {
                [
                    "--data",
                    "--post",
                    "--upload",
                    "--form",
                    "--json",
                    "--request",
                ]
                .iter()
                .any(|o| a.starts_with(o))
                    || ["-d", "-F", "-T", "-X"].iter().any(|o| a.starts_with(o))
            });
            Err(if sends { Why::Publishes } else { Why::Unclear })
        }
        "cmake" => {
            // `-E` and `-P` run commands and scripts.
            let other = |a: &&str| {
                ["-E", "-P", "--install", "--open", "--workflow"]
                    .iter()
                    .any(|o| a.starts_with(o))
            };
            values(args, "-t", &["--target"])
                .iter()
                .filter(|t| **t != "all")
                .try_for_each(|t| named(t))?;
            // `cmake --build build --target test flash`, `cmake --build build -- flash`
            if args.contains(&"--build") {
                let valued = ["--build", "-j", "--parallel", "--config", "-t", "--target"];
                let more = plain(args, &valued);
                more.iter().try_for_each(|t| named(t))?;
            }
            when(!args.iter().any(other), Why::Unclear)
        }
        "zig" if ["test", "fmt", "ast-check"].contains(&first) => Ok(all),
        "nix" => when(
            matches!(args, ["flake", "check", ..] | ["build", ..]),
            Why::Unclear,
        ),
        "mvn" | "mvnw" => {
            let valued = ["-pl", "-P", "-s", "-f", "-rf", "--file", "-T"];
            let said = plain(args, &valued);
            said.iter().try_for_each(|w| harmful(w))?;
            when(
                !said.is_empty() && said.iter().all(|goal| listed(MAVEN_GOALS, goal)),
                Why::Unclear,
            )
        }

        "sed" => when(only_prints(args), Why::Unclear),
        "find" => {
            let acts = |a: &&str| {
                ["-exec", "-ok", "-delete", "-fprint", "-fls"]
                    .iter()
                    .any(|o| a.starts_with(o))
            };
            when(!args.iter().any(acts), Why::Unclear)
        }
        "rm" | "rmdir" | "mv" | "cp" | "ln" | "tee" | "touch" | "chmod" | "install" | "dd"
        | "truncate" | "tar" | "unzip" => {
            let leaves = |a: &&str| paths(a, step.depth) == Err(Why::Outside);
            match args.iter().any(leaves) {
                true => Err(Why::Outside),
                // Also in the repo: the files here are the user's own.
                false => Err(Why::Unclear),
            }
        }

        "prisma" => when(["validate", "format"].contains(&first), Why::Unclear),
        "pre-commit" if first == "install" => Err(Why::Repo),
        "pre-commit" | "cypress" if first == "run" => Ok(all),
        "meson" if first == "setup" => Ok(all),
        "nx" | "turbo" | "lerna" | "moon" => {
            let mut said = plain(args, &["--base", "--head", "--parallel"]);
            said.retain(|w| !["run", "affected", "run-many"].contains(w));
            said.extend(values(args, "-t", &["--target", "--targets"]));
            every(&said, reads(name, step)).map(|()| all)
        }
        // They get what the project needs, and keep it in the project or in a cache.
        "composer" if first == "install" => Ok(all),
        "composer" if first == "global" => Err(Why::Installs),
        "dotnet" if first == "restore" => Ok(all),
        "dotnet" if first == "tool" => when(args.starts_with(&["tool", "restore"]), Why::Installs),
        // Only collects the files in a folder.
        "dotnet" if first == "publish" => Err(Why::Unclear),
        "mix" if first == "deps.get" => Ok(all),
        "mix" if first.starts_with("local.") => Err(Why::Installs),
        "flutter" | "dart" if first == "pub" => match args {
            ["pub", "get", ..] => Ok(all),
            ["pub", "global", ..] => Err(Why::Installs),
            _ => Err(Why::Unclear),
        },

        _ if listed(CHECK_TOOLS, name) || listed(HARMLESS_IN_THE_REPO, name) => Ok(all),
        _ if listed(TASK_RUNNERS, name) => tasks(name, args, step).map(|()| all),
        // Rails writes this step for every new app. It only touches the database of the tests.
        "rails" if first == "db:test:prepare" => {
            let words = plain(args, &[]);
            let known = |w: &str| {
                if w == "db:test:prepare" {
                    Ok(())
                } else {
                    named(w)
                }
            };
            words.iter().try_for_each(|w| known(w)).map(|()| all)
        }
        _ if listed(SUBCOMMANDS, name) => {
            let (_, rest) = split(args, &[]).ok_or(Why::Unclear)?;
            let words = plain(rest, &[]);
            match first {
                // What runs has to come next. Behind an option it could be its value.
                "run" | "task" => match rest {
                    [inner, rest @ ..] if !inner.starts_with('-') => {
                        called(inner, reads(name, step))?;
                        script_arguments(rest)?;
                    }
                    _ if name == "cypress" => {}
                    _ => return Err(Why::Unclear),
                },
                _ => named(first)?,
            }
            // `rails test db:reset`
            let tasks = words.iter().filter(|w| w.contains(':') && !w.contains('/'));
            tasks.copied().try_for_each(named)?;
            Ok(all)
        }
        _ if listed(INSTALLERS, name) => Err(Why::Installs),
        // These only look, or work on something local.
        _ if step.read
            && listed(PUBLISHERS, name)
            && listed(
                "build check types typegen status diff synth lint validate ls package",
                first,
            ) =>
        {
            Err(Why::Unclear)
        }
        _ if listed(PUBLISHERS, name) => Err(Why::Publishes),
        _ if listed(SETTINGS, name) => Err(Why::Settings),
        _ if program.contains('/') => script(program, args),
        // Unknown. Its words can still say what it does.
        _ => {
            *unknown = true;
            let harm = harmful(name).and_then(|()| harmful(first));
            Err(harm.err().unwrap_or(Why::Unclear))
        }
    }
}

/// Settings that are only for tests or an example: `.env.test`.
fn settings_of_tests(file: &str) -> bool {
    let name = file.rsplit('/').next().unwrap_or(file);
    has(name, "test tests testing ci example sample") && !file.contains('$')
}

/// The same for what stands in the scripts of a repo and seldom in a workflow. `None` for a program
/// that has the same rule in both.
fn known_inside(name: &str, args: &[&str], step: Step) -> Result<Option<usize>, Why> {
    let all = args.len();
    let first = plain(args, &[]).first().copied().unwrap_or("");
    let when = |good: bool| {
        if good {
            Ok(Some(all))
        } else {
            Err(Why::Unclear)
        }
    };
    match name {
        "cross-env" | "cross-env-shell" | "dotenv" | "env-cmd" | "bash" | "sh" | "zsh" | "dash" => {
            let words = [&[name], args].concat();
            let Some((inner, _)) = launched(&words) else {
                return Ok(None);
            };
            let own = match inner {
                Inner::Words(rest) => all - rest.len(),
                Inner::Text(_) => all - 1,
            };
            let settings = &args[..own];
            if name.starts_with("cross-env") {
                let known =
                    |a: &&str| assignment(a).map_or(Err(Why::Unclear), |(n, v)| variable(n, v));
                settings.iter().try_for_each(known)?;
            } else if name == "dotenv" || name == "env-cmd" {
                let files = values(settings, "-e", &["--file"]);
                let files = [files, values(settings, "-f", &[])].concat();
                let options = settings
                    .iter()
                    .filter(|a| a.starts_with('-'))
                    .all(|a| ["-e", "-f", "--file", "--"].contains(a));
                if files.is_empty() || !options || !files.iter().all(|f| settings_of_tests(f)) {
                    return Err(Why::Unclear);
                }
            } else {
                let known = |a: &&str| {
                    a.starts_with('-') && a[1..].chars().all(|c| "ceuxo".contains(c))
                        || *a == "pipefail"
                };
                if !settings.iter().all(known) {
                    return Err(Why::Unclear);
                }
            }
            match inner {
                Inner::Words(rest) => tool(rest, step)?,
                Inner::Text(text) => {
                    let mut step = step;
                    step.deep += 1;
                    if step.deep > MOST_DEEP {
                        return Err(Why::Unclear);
                    }
                    let commands = shell::commands(text).ok_or(Why::Unclear)?;
                    let mut worst = Ok(());
                    for command in &commands {
                        if let Err(why) = one(command, &mut step)
                            && worst.err().is_none_or(|w: Why| why.weight() > w.weight())
                        {
                            worst = Err(why);
                        }
                    }
                    worst?;
                }
            }
            // All of them are judged.
            Ok(Some(0))
        }
        "run-s" | "run-p" | "npm-run-all" | "npm-run-all2" | "concurrently" => {
            // The caller reads what they start.
            let started = several(name, args).ok_or(Why::Unclear)?;
            started.iter().try_for_each(|s| harmful(s))?;
            Ok(Some(0))
        }
        "mise" => {
            let rest = plain(args, &[]);
            let names = rest.get(1..).unwrap_or_default();
            if !listed("run r", first) || names.is_empty() {
                return Err(Why::Unclear);
            }
            names.iter().try_for_each(|n| called(n, step))?;
            Ok(Some(all))
        }
        "lefthook" => when(first == "run"),
        // They write files that no person edits: the client in `node_modules`, the types of the
        // bindings, the patches of the project's own packages.
        "prisma" if first == "generate" => when(true),
        "wrangler" if first == "types" => when(true),
        "patch-package" => when(args.is_empty()),
        "husky" => when(args.is_empty() || args == ["install"]),
        "only-allow" => when(args.len() == 1),
        _ => Ok(None),
    }
}

/// What `run-s`, `npm-run-all` and `concurrently` start: patterns for scripts, or commands. `None`
/// with an option that no rule knows.
pub(crate) fn several<'b>(name: &str, args: &[&'b str]) -> Option<Vec<&'b str>> {
    const ALL: &str = "\
        -s -p -l -n -c --sequential --serial --parallel --print-label --print-name \
        --continue-on-error --silent --race --aggregate-output";
    const FLAGS: &str = "\
        -k --kill-others --kill-others-on-fail -r --raw -g --group --no-color --timings";
    const VALUED: &str = "\
        -n --names -c --prefix-colors -p --prefix -s --success -m --max-processes --hide -i \
        --name-separator -l --prefix-length";
    let concurrently = name == "concurrently";
    let mut out = vec![];
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let (option, value) = match arg.split_once('=') {
            Some((option, _)) => (option, true),
            None => (*arg, false),
        };
        match concurrently {
            _ if !arg.starts_with('-') => out.push(*arg),
            true if listed(FLAGS, arg) => {}
            true if listed(VALUED, option) => {
                if !value {
                    args.next()?;
                }
            }
            false if listed(ALL, arg) => {}
            _ => return None,
        }
    }
    // `{1}` is an argument that somebody gives.
    (!out.iter().any(|t| t.contains('{'))).then_some(out)
}

/// `make lint test`, `./gradlew :app:check`
fn tasks(name: &str, args: &[&str], step: Step) -> Result<(), Why> {
    let gradle = name.starts_with("gradle");
    let valued: &[&str] = match gradle {
        true => &["-x", "-p", "-P", "-b"],
        false => &["-C", "-f", "--file"],
    };
    let mut said = plain(args, valued);
    said.retain(|w| !w.chars().all(|c| c.is_ascii_digit()));
    for word in &said {
        if let Some((variable_name, value)) = assignment(word) {
            variable(variable_name, value)?;
            if !["V", "VERBOSE"].contains(&variable_name) {
                return Err(Why::Unclear);
            }
        }
    }
    said.retain(|w| assignment(w).is_none());
    // The number of jobs.
    said.retain(|w| *w != "$()");
    if said.len() > 1 {
        // Removes what a build made.
        said.retain(|w| *w != "clean");
    }
    // On their own these build, or run the tests.
    if said.is_empty() && ["make", "gmake", "rake", "ninja"].contains(&name) {
        return Ok(());
    }
    every(&said, reads(name, step))
}

/// For the tasks of `name`: they are read only if it is one of [`READ`].
fn reads(name: &str, step: Step) -> Step {
    Step {
        read: step.read && listed(READ, name),
        ..step
    }
}

fn cargo(args: &[&str], mut step: Step) -> Result<(), Why> {
    step.deep += 1;
    step.read = false;
    if step.deep > MOST_DEEP {
        return Err(Why::Unclear);
    }
    let Some((command, rest)) = split(args, &[]) else {
        return Err(Why::Unclear);
    };
    let next = plain(
        rest,
        &[
            "--manifest-path",
            "--config",
            "--ignore",
            "-D",
            "--deny",
            "--file",
            "-f",
            "--target",
        ],
    )
    .first()
    .copied();
    match command {
        // Their other commands change files.
        "audit" if !matches!(next, None | Some("bin")) => Err(Why::Unclear),
        "deny" if !matches!(next, None | Some("check" | "list" | "fetch")) => Err(Why::Unclear),
        "vet" if !matches!(next, None | Some("check")) => Err(Why::Unclear),
        "test" | "t" | "check" | "c" | "build" | "b" | "clippy" | "fmt" | "doc" | "d"
        | "nextest" | "deny" | "audit" | "bench" | "udeps" | "machete" | "tree" | "metadata"
        | "semver-checks" | "msrv" | "vet" | "fetch" | "sort" | "shear" | "tarpaulin" => Ok(()),
        // They run another command of cargo.
        "hack" | "miri" | "careful" | "llvm-cov" | "insta" => {
            match rest_from(
                rest,
                &["--features", "--skip", "--depth", "-p", "--package"],
            ) {
                Some(rest) => cargo(rest, step),
                None if command == "llvm-cov" => Ok(()),
                None => Err(Why::Unclear),
            }
        }
        // The repo's own program. Its name has to be there.
        "run" | "r" => {
            let long = ["--bin", "--package", "--example"];
            let names = values(rest, "-p", &long);
            let xtask = names == ["xtask"];
            if !xtask {
                every(&names, step)?;
            }
            let start = rest.iter().position(|a| *a == "--").map(|i| i + 1);
            let said = &rest[start.unwrap_or(rest.len())..];
            if xtask || !said.is_empty() {
                every(said, step)?;
            }
            let extra = plain(
                &rest[..start.unwrap_or(rest.len())],
                &["-p", "--bin", "--package", "--example", "--features"],
            );
            match (extra.is_empty(), step.job_writes) {
                (false, _) => Err(Why::Unclear),
                (true, true) => Err(Why::JobWrites),
                (true, false) => Ok(()),
            }
        }
        "xtask" => match step.job_writes {
            true => Err(Why::JobWrites),
            false => every(rest, step),
        },
        "publish" if dry_run(rest) => Ok(()),
        "publish" | "yank" | "owner" | "login" | "release" => Err(Why::Publishes),
        "install" | "binstall" | "uninstall" => Err(Why::Installs),
        _ => Err(Why::Unclear),
    }
}

/// `sed` with nothing but `s/a/b/`, `1d` or `2p`. Its other commands can write files and run
/// programs.
fn only_prints(args: &[&str]) -> bool {
    let prints = |script: &str| {
        // `$` at the end of a pattern or as the last line, but no variable.
        let mut after = script.split('$').skip(1);
        if after.any(|s| s.starts_with(|c: char| c.is_ascii_alphanumeric() || "_({".contains(c))) {
            return false;
        }
        let mut chars = script.chars();
        if chars.next() == Some('s')
            && let Some(mark) = chars.next()
        {
            let parts: Vec<&str> = script[1..].split(mark).collect();
            return parts.len() == 4
                && parts[3]
                    .chars()
                    .all(|c| "gpI".contains(c) || c.is_ascii_digit());
        }
        script.strip_suffix(['d', 'p']).is_some_and(|lines| {
            lines
                .chars()
                .all(|c| c.is_ascii_digit() || "$,".contains(c))
        })
    };
    let flags = args.iter().filter(|a| a.starts_with('-'));
    let script = args.iter().find(|a| !a.starts_with('-'));
    flags.clone().all(|f| ["-n", "-E", "-r"].contains(f)) && script.is_some_and(|s| prints(s))
}

/// What `uv run` or `poetry run` starts: a program, or a script of the project.
fn in_project(args: &[&str], valued: &[&str], step: Step) -> Result<usize, Why> {
    let rest = rest_from(args, valued).ok_or(Why::Unclear)?;
    match step.job_writes {
        true => tool(rest, step)?,
        false => tool_or_script(rest, step)?,
    }
    Ok(args.len() - rest.len())
}

/// The program of a package: `npx --yes prettier@3 --check .`, `npx @biomejs/biome ci`. `Ok` has
/// how many arguments stand before it.
fn package(args: &[&str], step: Step) -> Result<usize, Why> {
    const FLAGS: &[&str] = &[
        "-y",
        "--yes",
        "--no",
        "--no-install",
        "-q",
        "--quiet",
        "--bun",
        "--",
    ];
    let start = args.iter().position(|a| !FLAGS.contains(a));
    let Some((spec, rest)) = start.and_then(|i| args[i..].split_first()) else {
        return Err(Why::Unclear);
    };
    harmful(spec)?;
    // `user/eslint` and `https://...` are somebody's repo, not the package of that name.
    if spec.contains(':') || (spec.contains('/') && !spec.starts_with('@')) {
        return Err(Why::Unclear);
    }
    let name = spec.rsplit('/').next().unwrap_or(spec);
    let name = name.split('@').next().unwrap_or(name);
    tool(&[&[name], rest].concat(), step)?;
    // `--no-install` is no installation, so these flags are not looked at again.
    Ok(0)
}

fn js_packages(manager: &str, args: &[&str], mut step: Step) -> Result<usize, Why> {
    step.deep += 1;
    if step.deep > MOST_DEEP {
        return Err(Why::Unclear);
    }
    let mut valued = vec![
        "--prefix",
        "-C",
        "--dir",
        "--cwd",
        "--filter",
        "-F",
        "--workspace",
    ];
    if manager == "npm" {
        valued.push("-w");
    }
    let all = args.len();
    let global = args
        .iter()
        .any(|a| *a == "-g" || a.starts_with("--global") || a.starts_with("--location"));
    let Some((command, rest)) = split(args, &valued) else {
        // `yarn` alone installs, `npm` alone prints its help.
        return Ok(all);
    };
    let nested = |rest: &[&str], own: usize| Ok(all - rest.len() + own);
    let packages = !plain(rest, &valued).is_empty();
    match command {
        _ if global && command != "test" => Err(Why::Installs),
        // Into the `node_modules` of the repo.
        "ci" | "clean-install" => Ok(all),
        "install" | "i" if !packages => Ok(all),
        "install" | "i" | "add" | "remove" | "update" | "upgrade" | "up" => Err(Why::Unclear),
        "global" | "link" => Err(Why::Installs),
        "audit" if rest.contains(&"fix") || rest.contains(&"--fix") => Err(Why::Unclear),
        "test" | "t" => script_arguments(rest).map(|()| all),
        "audit" | "ls" | "list" | "outdated" | "why" => Ok(all),
        "run" | "run-script" => match split(rest, &valued) {
            Some((script, rest)) => {
                called(script, step)?;
                arguments(script, rest, step)?;
                script_arguments(rest)?;
                Ok(all)
            }
            None => Err(Why::Unclear),
        },
        "exec" | "x" | "dlx" => nested(rest, package(rest, step)?),
        "workspace" if manager == "yarn" => match rest {
            [_, rest @ ..] => nested(rest, js_packages(manager, rest, step)?),
            _ => Err(Why::Unclear),
        },
        "workspaces" if manager == "yarn" => match rest {
            ["foreach", rest @ ..] => {
                let rest = rest_from(rest, &["--from", "--include", "--exclude", "-j"])
                    .ok_or(Why::Unclear)?;
                nested(rest, js_packages(manager, rest, step)?)
            }
            _ => Err(Why::Unclear),
        },
        // yarn 1 doesn't know the option, and publishes.
        "publish" if manager != "yarn" && dry_run(rest) => Ok(all),
        "pack" if dry_run(rest) => Ok(all),
        "publish" | "unpublish" | "deprecate" | "dist-tag" | "owner" | "access" => {
            Err(Why::Publishes)
        }
        "npm" if manager == "yarn" => Err(Why::Publishes),
        // Makes a commit and a tag.
        "version" => Err(Why::Repo),
        "login" | "adduser" | "logout" | "token" | "config" | "set" => Err(Why::Settings),
        // `yarn lint` and `yarn eslint .`, a script or a program. npm has neither.
        name if manager != "npm" => {
            let words = [&[name], rest].concat();
            match look(&words, step) {
                // The caller reads the script, or says that there is none.
                Err(No::Unknown(_)) if step.read => {
                    called(name, step)?;
                    script_arguments(rest)?;
                    arguments(name, rest, step)?;
                }
                _ => tool_or_script(&words, step)?,
            }
            Ok(all - rest.len() - 1)
        }
        _ => Err(Why::Unclear),
    }
}

/// `--dry-run`, and nothing that takes it back: `--dry-run false`, `--no-dry-run`.
fn dry_run(args: &[&str]) -> bool {
    let others = |a: &&&str| a.contains("dry") || **a == "false";
    args.contains(&"--dry-run") && args.iter().filter(others).all(|a| *a == "--dry-run")
}

fn git(args: &[&str]) -> Result<(), Why> {
    match split(args, &["-C"]) {
        // `-c core.pager=x` can start a program.
        _ if args.contains(&"-c") => match split(args, &["-C", "-c"]) {
            Some(("push", _)) => Err(Why::Publishes),
            _ => Err(Why::Unclear),
        },
        Some(("push" | "send-email", _)) => Err(Why::Publishes),
        Some(("config", rest)) => {
            let reads = |a: &&str| a.starts_with("--get") || ["--list", "-l"].contains(a);
            match rest.first() == Some(&"get") || rest.iter().any(reads) {
                true => Ok(()),
                false => Err(Why::Settings),
            }
        }
        Some((
            "diff" | "status" | "log" | "show" | "rev-parse" | "rev-list" | "ls-files" | "ls-tree"
            | "describe" | "merge-base" | "grep" | "cat-file" | "blame" | "check-ignore"
            | "diff-index" | "diff-files" | "version",
            _,
        )) => Ok(()),
        Some(_) => Err(Why::Repo),
        None => Err(Why::Unclear),
    }
}

/// A script of the repo. Its name and each of its arguments have to name a check.
fn owned(path: &str, args: &[&str], step: Step) -> Result<(), Why> {
    harmful(path)?;
    args.iter().try_for_each(|a| harmful(a))?;
    if inside(path, step.depth).is_err() {
        return Err(Why::Unclear);
    }
    if step.read {
        // The caller reads the file.
        return args.iter().try_for_each(|a| named(a));
    }
    let file = path.rsplit('/').next().unwrap_or(path);
    let stem = file.rsplit_once('.').map_or(file, |(stem, _)| stem);
    // `test/all.rb` is a check because of its folder.
    let tests = path
        .split('/')
        .rev()
        .skip(1)
        .any(|dir| ["test", "tests", "spec"].contains(&dir));
    match tests && !words_of(stem).is_empty() {
        true => plain_name(stem)?,
        false => named(stem)?,
    }
    args.iter().try_for_each(|a| named(a))?;
    match step.job_writes {
        true => Err(Why::JobWrites),
        false => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A tool that changes files doesn't run, and the user is told how it only checks them.
    #[test]
    fn the_form_that_only_checks_is_named() {
        let cases = [
            ("npx prettier --write src", Some("npx prettier --check src")),
            ("npx prettier@3 -w .", Some("npx prettier@3 --check .")),
            ("npm run lint -- --fix", Some("npm run lint")),
            (
                "npx eslint . --fix --ext .ts",
                Some("npx eslint . --ext .ts"),
            ),
            ("biome check --write --unsafe .", Some("biome check .")),
            (
                "uv run ruff format src",
                Some("uv run ruff format --check src"),
            ),
            ("ruff check --fix .", Some("ruff check .")),
            ("black .", Some("black --check .")),
            ("cargo fmt --all", Some("cargo fmt --check --all")),
            ("cargo +nightly fmt", Some("cargo +nightly fmt --check")),
            (
                "terraform fmt -recursive",
                Some("terraform fmt -check -recursive"),
            ),
            (
                "dart format .",
                Some("dart format --output=none --set-exit-if-changed ."),
            ),
            ("bundle exec rubocop -A", Some("bundle exec rubocop")),
            ("npx jest --ci -u", Some("npx jest --ci")),
            ("npm test -- -u", Some("npm test")),
            ("dprint fmt", Some("dprint check")),
            // There is no form that fails.
            ("gofmt -w .", None),
            ("go fmt ./...", None),
        ];
        for (text, form) in cases {
            let not_here = judge(text, None, false).unwrap_err();
            assert_eq!(not_here.why, Why::Rewrites, "{text}");
            assert_eq!(not_here.check.as_deref(), form, "{text}");
            // The form itself may run here.
            if let Some(form) = form {
                assert!(judge(form, None, false).is_ok(), "{form}");
            }
        }
    }

    /// Runs here.
    const HERE: &[&str] = &[
        "cargo test --workspace",
        "cargo +nightly fmt --all -- --check",
        "cargo build --release",
        "go test -race -coverprofile=coverage.out ./...",
        "go run honnef.co/go/tools/cmd/staticcheck@latest ./...",
        "npm ci",
        "npm ci --prefix wizard --no-audit",
        "npm test -- --coverage",
        "npm run lint --if-present",
        "npm run test:unit",
        "yarn install --frozen-lockfile\nyarn lint && yarn tsc --noEmit",
        "pnpm -r run build",
        "pnpm --filter web exec eslint .",
        "npx --yes prettier@3 --check .",
        "npx @biomejs/biome ci .",
        "./node_modules/.bin/jest",
        "python -m pytest -q",
        "uv sync --frozen\nuv run --frozen mypy src",
        "poetry run pytest",
        "bundle exec rake",
        "bundle exec rspec",
        "bin/rails test",
        "php artisan test",
        "vendor/bin/phpunit",
        "composer install --prefer-dist",
        "./gradlew clean check --no-daemon",
        "./gradlew :app:testDebugUnitTest",
        "mvn -B clean verify",
        "mvn -B package --file pom.xml",
        "dotnet restore\ndotnet build --no-restore\ndotnet test",
        "make",
        "make -j 4 lint test",
        "make ci",
        "./scripts/ci.sh",
        "bash -e scripts/run-tests.sh",
        "terraform fmt -check -recursive",
        "terraform init -backend=false && terraform validate",
        "git diff --exit-code",
        "npm run build\nif [ -n \"$(git status --porcelain)\" ]; then\n  echo changed\n  exit 1\nfi",
        "cd web && npm test && cd ..",
        "for d in a b; do\n  (cd app && go vet ./...)\ndone",
        "xvfb-run -a npm test",
        "timeout 60 cargo test 2>&1",
        "CI=true npm test > /dev/null",
        "npx turbo run lint test --filter=web",
        "npx nx affected -t lint test",
        "cmake -B build && cmake --build build && ctest --test-dir build",
        "pre-commit run --all-files",
        "deno fmt --check",
        "exit 1",
        "npx c8 npm test",
        "ng test --watch=false",
        "go build -o bin/app ./...",
        "npm run lint -- src",
        "deno task test",
        "NODE_OPTIONS=--max-old-space-size=4096 npm test",
        "RUSTFLAGS='-D warnings' RUST_BACKTRACE=1 cargo test",
        "NODE_ENV=test TZ=UTC DATABASE_URL=postgres://a@localhost:5432/b npm test",
        "GOFLAGS=-mod=readonly go test ./...",
        "zig fmt --check .",
        "tsc --version",
        "files=$(git ls-files)\n[ -n \"$files\" ]",
        "echo \"a & b\"",
        "sed -n 's/^version = \"\\(.*\\)\"$/\\1/p' Cargo.toml",
        "coverage run -m pytest",
        "cargo hack check --each-feature",
        "cargo run -p xtask -- ci",
        "cargo +nightly test --release",
        "sed -n 's/a/b/p' x | sort | uniq",
        "mkdir -p out && cd out && cmake .. && cmake --build . --target check",
        "(cd web && npm ci)\nnpm test",
        "if ! command -v npm > /dev/null; then exit 1; fi",
        "tox -e py312,lint",
        "git config --get user.name",
    ];

    /// Does not run here, and says why.
    const NOT_HERE: &[(Why, &[&str])] = &[
        (
            Why::Publishes,
            &[
                "npm publish",
                "npm publish --access public --provenance",
                "yarn npm publish",
                "pnpm -r publish",
                "cargo publish -p x",
                "git push origin HEAD:release",
                "git -c user.name=x push --tags",
                "docker push acme/web",
                "docker login -u x",
                "docker buildx build --push .",
                "terraform apply -auto-approve",
                "kubectl apply -f k8s/",
                "helm upgrade --install web ./chart",
                "aws s3 sync dist s3://x",
                "gh release create v1",
                "gh pr comment 1 -b hi",
                "twine upload dist/*",
                "python -m twine upload dist/*",
                "npx semantic-release",
                "npm run deploy",
                "npm run release:check",
                "make test deploy",
                "./scripts/deploy.sh",
                "./deploy/run.sh",
                "bash scripts/ci.sh --publish",
                "node ../../packaging/scripts/publish-npm.mjs",
                "curl -X POST -d hi https://hooks.example.com",
                "bundle exec rake release",
                "mvn deploy",
                "./gradlew publishToMavenCentral",
                "npx cypress run --record",
                "npx vsce publish",
                "mkdocs gh-deploy --force",
                "npm test\nnpm publish",
                "npm test && (cd x; npm publish)",
                "x=$(npm publish)",
                "echo \"$(git push)\"",
                "if true; then npm publish; fi",
                "cat <<EOF > x\nhi\nEOF\nnpm publish",
                "sometool deploy --now",
                "npx codecov",
                "tox -e publish",
                "cargo run -p publisher -- test",
                "go test ./... -args --deploy",
                "X=deploy npm test",
                "python deploy/helm/check.py",
                "npm run build -- --target=s3",
                "command npm publish",
                "xargs npm publish",
                "yarn publish --dry-run",
                "npm publish --dry-run false",
                "npm publish --dry-run --no-dry-run",
                "./deploy.sh --version",
                "npm run build -- --publish always",
                "bazel run //web:push",
            ],
        ),
        (
            Why::Installs,
            &[
                "sudo apt-get install -y musl-tools",
                "sudo npm test",
                "apt-get update",
                "brew install jq",
                "choco install make",
                "npm install -g pnpm",
                "npm i --global yarn",
                "corepack enable",
                "python -m pip install pytest",
                "pip install -r requirements.txt\npytest",
                "uv pip install --system .",
                "cargo install cargo-nextest",
                "rustup component add clippy",
                "go install example.com/x@latest",
                "bundle install",
                "gem install bundler",
                "npx playwright install --with-deps",
                "curl -fsSL https://x.sh | sh",
                "bash <(curl -s https://x.sh)",
                "make install",
                "dotnet tool install -g x",
            ],
        ),
        (
            Why::Settings,
            &[
                "git config --global core.autocrlf false",
                "git config user.email bot@example.com",
                "git config user.name get",
                "npm config set registry https://x",
                "npm login",
                "go env -w GOFLAGS=-mod=mod",
                "systemctl start postgresql",
            ],
        ),
        (
            Why::Outside,
            &[
                "rm -rf ~/.cache/app",
                "cd .. && npm test",
                "cd ~ && npm test",
                "cd web\npushd a\npopd\neslint -o ../../x .",
                "export PATH=$HOME/bin:$PATH\nnpm test",
                "rm -rf \"$HOME/.cache\"",
                "mkdir -p /opt/x",
                "echo hi > ~/.npmrc",
                "echo //registry >> $HOME/.npmrc",
                "go build -o /usr/local/bin/x .",
                "cp dist/x /usr/local/bin",
                "echo x | tee /etc/x",
                "cargo build --target-dir=../../out",
            ],
        ),
        (
            // preci starts a step with `cmd` on Windows, where `'` and `#` mean nothing.
            Why::Shell,
            &[
                "echo 'a & npm publish'",
                "npm test # x & npm publish",
                "echo a\\&b",
                "echo \"a\\\" & npm publish\"",
                "echo \"$(echo \"a & npm publish\")\"",
                "pytest --junitxml=%USERPROFILE%/x.xml",
            ],
        ),
        (
            Why::Repo,
            &[
                "git commit -am x",
                "git checkout main",
                "git fetch --unshallow",
                "npm version patch",
                "pre-commit install",
            ],
        ),
        (
            Why::OnlyOnGitHub,
            &[
                "echo \"v=1\" >> \"$GITHUB_OUTPUT\"",
                "cargo test > $RUNNER_TEMP/x",
            ],
        ),
        (
            Why::Unclear,
            &[
                "cp .env.example .env",
                "echo SECRET=x > .env",
                "rm -rf dist",
                "docker compose up --detach",
                "docker build .",
                "npx prisma generate",
                "npm run start",
                "npm run db:seed",
                "npm run test:prod",
                "npm install left-pad",
                "./scripts/setup-tests.sh",
                "./scripts/run.sh",
                "$HEALTHY",
                "bash -c 'npm publish'",
                "bash scripts/run.sh -n",
                "node -e 'x()'",
                "eval \"$X\"",
                "curl -fsS http://localhost:8787/healthz",
                "find . -name x -delete",
                "sed -i s/a/b/ x",
                "../other/test.sh",
                "/opt/test.sh",
                "somebody-elses-tool --all",
                "eslint . > report.txt",
                "npm audit fix",
                "just",
                "cargo test $FLAGS",
                "VERSION=$(cat v) npm test",
                "export X",
                "set -a\nx=1",
                "make --eval=x test",
                "GOFLAGS=-toolexec=x go test ./...",
                "RUSTFLAGS='-C linker=x' cargo test",
                "NODE_OPTIONS='--require x' npm test",
                "LD_PRELOAD=x npm test",
                "GIT_SSH_COMMAND=x npm test",
                "PATH=bin npm test",
                "HOOK=./x.sh npm test",
                "uv run coverage x",
                "npm run test-\u{e9}t\u{e9}",
                "npx somebody/eslint .",
                "cmake --build build --target test flash",
                "cmake --build build -- flash",
                "sed \"s/a/$X/\" x",
                "jest --watchAll",
                "cargo run -- check",
                "cargo run -p xtask -- docs --check",
                "git -c core.pager=x diff",
                "echo publish | xargs npm",
                "npm run lint:fix",
                "pytest --exec x",
            ],
        ),
    ];

    #[test]
    fn checks_run_here() {
        let held = HERE.iter().filter_map(|t| judge(t, None, false).err());
        assert_eq!(held.collect::<Vec<_>>(), []);
    }

    #[test]
    fn the_rest_does_not_and_says_why() {
        let mut wrong = vec![];
        for (why, texts) in NOT_HERE {
            for text in *texts {
                let got = judge(text, None, false).map_err(|n| n.why);
                if got != Err(*why) {
                    wrong.push((text, got, why));
                }
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    #[test]
    fn the_reason_names_the_command() {
        let got = judge("npm ci\nnpm test\nnpm publish --tag next", None, false).unwrap_err();
        assert_eq!(got.line, "npm publish --tag next");
    }

    #[test]
    fn a_check_in_a_step_that_also_does_something_else_is_named() {
        let check = |text| judge(text, None, false).unwrap_err().check;
        let pytest = Some("pytest -k \"a b\"".to_string());
        assert_eq!(
            check("pip install -r requirements.txt\npytest -k 'a b'"),
            pytest
        );
        assert_eq!(
            check("npm run build && npm publish").unwrap(),
            "npm run build"
        );
        assert_eq!(check("echo test\nnpm ci\nnpm publish"), None);
        assert_eq!(check("pip install pytest"), None);
    }

    #[test]
    fn a_job_that_may_write_runs_only_tools_that_are_known() {
        for text in ["npm test", "cargo clippy", "npm run lint"] {
            assert_eq!(judge(text, None, true), Ok(()), "{text}");
        }
        for text in [
            "./scripts/ci.sh",
            "python tools/check.py",
            "cargo run --bin check",
        ] {
            let got = judge(text, None, true).map_err(|n| n.why);
            assert_eq!(got, Err(Why::JobWrites), "{text}");
        }
    }
}
