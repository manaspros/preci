//! Why a command is not for a person's own computer, and what a step is about.
//!
//! Nothing here lets a command run. That is up to [`crate::known`], which knows every word of what
//! runs unasked. These lists choose the reason that a person reads, and what is not even offered:
//! what publishes, installs, deletes data or changes the machine. A command that is missing in them
//! is still not run. It is offered with its text.

use std::collections::BTreeMap;

use preci_core::config::CheckKind;

use crate::shell::{self, Command};
use crate::{NotHere, Why, shows};

/// More programs than this that start each other are not followed.
const MOST_DEEP: u8 = 20;

/// `Err` with the reason when something in the step does harm, needs what isn't here or can't be run
/// as it is. `Ok` doesn't mean that it may run: only [`crate::known`] says so. `dir` is the folder
/// that it starts in.
pub(crate) fn judge(text: &str, dir: Option<&str>) -> Result<(), NotHere> {
    judge_but(text, dir, &[])
}

/// [`judge`] for a machine that is thrown away, where the reasons in `fine` are no harm.
pub(crate) fn judge_but(text: &str, dir: Option<&str>, fine: &[Why]) -> Result<(), NotHere> {
    let mut worst: Option<NotHere> = None;
    let mut add = |why: Why, line: String| {
        if fine.contains(&why) {
            return;
        }
        if worst.as_ref().is_none_or(|w| rank(why) > rank(w.why)) {
            worst = Some(NotHere::new(why, line));
        }
    };
    let mut check = None;
    // How many folders below the root of the repo the commands run.
    let mut depth = 0;
    if let Some(dir) = dir
        && let Err(why) = change_folder(dir, &mut depth)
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
    if let Some((why, line)) = harm_anywhere(text, fine) {
        add(why, line);
    }
    match shell::commands(text) {
        Some(commands) => {
            // A `cd` in a subshell ends with it.
            let mut depths = vec![];
            for command in &commands {
                match command.scope {
                    1 => depths.push(depth),
                    -1 => depth = depths.pop().unwrap_or(depth),
                    _ => {}
                }
                if let Err(why) = one(command, &mut depth) {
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
        // Not understood. Its lines can still say what it is.
        None => {
            for piece in text.lines().chain(pieces(text)) {
                let words: Vec<&str> = piece.split_whitespace().collect();
                if let Err(why) = run(&words, depth) {
                    add(why, piece.trim().to_string());
                }
            }
            // Also when each line alone would be fine.
            add(
                Why::Unclear,
                text.trim().lines().next().unwrap_or("").to_string(),
            );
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
    // `cp .env.test .env` has the word, but checks nothing.
    if prepares_or_publishes(words) {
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

fn one(command: &Command, depth: &mut i32) -> Result<(), Why> {
    let words: Vec<&str> = command.words.iter().map(String::as_str).collect();
    let mut result = match strip_keywords(&words) {
        Ok(["cd" | "pushd", to]) => change_folder(to, depth),
        // Back to wherever it was. The root is the strictest guess.
        Ok(["popd"]) => {
            *depth = 0;
            Ok(())
        }
        Ok(words) => run(words, *depth),
        Err(why) => Err(why),
    };
    for file in &command.writes {
        if ["/dev/null", "/dev/stdout", "/dev/stderr", "/dev/tty"].contains(&file.as_str()) {
            continue;
        }
        // Also a file in the repo: a step that writes `.env` would replace the user's own.
        let why = inside(file, *depth).err().unwrap_or(Why::Unclear);
        if result.err().is_none_or(|r| rank(why) > rank(r)) {
            result = Err(why);
        }
    }
    result
}

/// Whether a command is a build, a test or a lint by its program and the names in it, and not one
/// that only looks at something: `ls tests`, `git diff`, `npm ls`. It says nothing about harm.
pub(crate) fn works_on_the_project(words: &[&str], kind: CheckKind) -> bool {
    // Heavy ones that `infer_kind` has no name for.
    const ALSO: &str = "check vet verify validate assemble e2e integration compile bench";
    let inner = innermost(words);
    if inner.len() != words.len() && works_on_the_project(inner, kind) {
        return true;
    }
    let [program, args @ ..] = words else {
        return false;
    };
    let name = tool_name(program);
    let said = plain(args, &[]);
    let first = said.iter().find(|w| !w.starts_with('+')).copied();
    let first = first.unwrap_or("");
    let looks = |a: &str| ["--help", "-h", "--version", "-V", "help"].contains(&a);
    if args.iter().any(|a| looks(a)) {
        return false;
    }
    let named = kind != CheckKind::Other || said.iter().any(|w| listed(ALSO, w));
    match name {
        "diff" | "cmp" => false,
        "cargo" => listed(
            "build b test t check c clippy bench nextest fmt hack llvm-cov tarpaulin miri",
            first,
        ),
        "go" => listed("build test vet", first),
        _ if listed(CHECK_TOOLS, name) => true,
        _ if listed(PACKAGE_MANAGERS, name) => {
            named
                && !listed(
                    "ci clean-install install i add remove ls list outdated why audit pack show \
                     publish lock update",
                    first,
                )
        }
        _ if listed(TASK_RUNNERS, name) || listed(SUBCOMMANDS, name) => named,
        _ => named && listed("mvn mvnw tox nox", name),
    }
}

/// Whether a command goes on until somebody stops it: a dev server, a watcher. Also true for one
/// that starts others by names that nobody looks up here.
pub(crate) fn endless(words: &[&str]) -> bool {
    const SERVERS: &str = "\
        nodemon ts-node-dev webpack-dev-server serve http-server live-server browser-sync \
        concurrently npm-run-all run-p run-s watchexec entr cargo-watch wait-on \
        start-server-and-test pm2 forever";
    // For others it is the number of workers, or the root of the workspace.
    const SHORT: &str = "tsc webpack rollup esbuild mocha tsup babel sass parcel vue-tsc";
    let words = without_keywords(words);
    let inner = innermost(words);
    if inner.len() != words.len() && endless(inner) {
        return true;
    }
    let [program, args @ ..] = words else {
        return false;
    };
    let name = tool_name(program);
    let name = name.split('@').next().unwrap_or(name);
    let said = plain(args, &[]);
    let first = said.first().copied().unwrap_or("");
    // For most tools that check, the first word is a file or a folder: `pytest server`.
    let modes = match name {
        "vitest" => "dev watch",
        "webpack" => "serve server s watch w",
        "karma" | "storybook" => "start dev",
        "ruff" => "server",
        _ if listed(CHECK_TOOLS, name) || listed(HARMLESS, name) => "",
        _ => "dev start serve server watch preview develop",
    };
    listed(SERVERS, name)
        || listed(modes, first)
        || (name == "vite" && !listed("build optimize", first))
        || args.iter().any(|arg| {
            let (option, value) = arg.split_once('=').unwrap_or((arg, ""));
            let on = !["false", "0"].contains(&value);
            let long = option.strip_prefix("--").unwrap_or("");
            on && (long.starts_with("watch")
                || ["serve", "ui", "open", "server"].contains(&long)
                || (option == "-w" && listed(SHORT, name)))
        })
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

/// The name of a script or task has to have one of these.
const CHECK_WORDS: &str = "\
    test tests testing runtests spec specs ci check checks lint linter linters linting format \
    formatting fmt prettier eslint type types typecheck typing typings tsc build builds \
    compile verify verifies validate unit e2e integration smoke coverage cov audit analyze \
    analyse analysis style clippy vet quality qa jest vitest pytest mypy ruff rspec rubocop \
    phpunit phpstan cypress playwright assemble credo dialyzer unittest breaking spotless \
    checkstyle classes ktlint detekt";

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

/// `echo`, `test -f x`, `cd web`: what stands between the checks of a step.
pub(crate) fn is_glue(words: &[&str]) -> bool {
    match words {
        [] => true,
        [name, ..] => listed(HARMLESS, name) || listed("cd pushd popd", name),
    }
}

pub(crate) fn prepares_or_publishes(words: &[&str]) -> bool {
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
        && (said.iter().any(|w| has(w, build))
            || (installs
                && listed(
                    "npm pnpm yarn bun cargo poetry pdm pipenv composer rye",
                    said[0],
                )))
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

/// Whether some word of a text starts something that surely does harm, whatever stands before it:
/// `doppler run -- vercel deploy`, `execFileSync("vercel", ["deploy"])`. The text may be of any
/// language, so only programs together with their own words count.
const MOST_WORDS: usize = 2000;

pub(crate) fn harm_anywhere(text: &str, fine: &[Why]) -> Option<(Why, String)> {
    let comment = |l: &&str| l.starts_with(['#', '*']) || l.starts_with("//");
    let lines = text.lines().map(str::trim).filter(|l| !comment(l));
    lines.flat_map(|line| line.split("; ")).find_map(|line| {
        let loads = has(line, "curl wget")
            && [
                "| sh", "| bash", "|sh", "|bash", "| sudo", "<(curl", "<(wget",
            ]
            .iter()
            .any(|s| line.contains(s));
        if loads && !fine.contains(&Why::Installs) {
            return Some((Why::Installs, line.to_string()));
        }
        pieces(line).find_map(|piece| {
            // A line that is longer than this is too long to show as well.
            let mut words = shows::words_in(piece);
            words.truncate(MOST_WORDS);
            if words
                .first()
                .is_some_and(|w| listed("echo printf console.log", w))
            {
                return None;
            }
            let mut harm = (0..words.len()).filter_map(|at| surely_harmful(&words[at..]));
            let why = harm.find(|why| !fine.contains(why))?;
            Some((why, piece.to_string()))
        })
    })
}

fn surely_harmful(words: &[&str]) -> Option<Why> {
    // What belongs to a program stands near it. A line can have thousands of words.
    const NEAR: usize = 40;
    let words = &words[..words.len().min(NEAR)];
    const ACTS: &str = "\
        deploy publish push apply destroy sync up rollout upload delete rm release promote rollback";
    const SYSTEM: &str = "apt apt-get brew choco winget scoop snap dnf yum apk pacman";
    let (program, args) = words.split_first()?;
    let name = program_name(program);
    // `yarn publish` doesn't know the option.
    if dry_run(args) && name != "yarn" {
        return None;
    }
    let said = plain(args, &[]);
    let first = said.first().copied().unwrap_or("");
    let says = |list: &str| said.iter().take(3).any(|w| listed(list, w));
    let option = |list: &str| args.iter().any(|a| listed(list, a));
    let lower = program.to_ascii_lowercase();
    let next = first.to_ascii_lowercase();
    let removes = says("rm rmdir shred") || option("-delete");
    let outside =
        |a: &&str| a.starts_with(['/', '~']) || a.starts_with("$HOME") || a.starts_with("..");
    let publishes = match name {
        "npm" | "pnpm" | "yarn" | "bun" | "cargo" | "poetry" | "uv" | "lerna" => {
            listed("publish unpublish", first)
        }
        "git" | "docker" | "podman" | "helm" => first == "push",
        "cypress" => option("--record"),
        "gh" => {
            first == "signoff" || (listed("release pr", first) && says("create merge upload edit"))
        }
        "terraform" | "tofu" | "terragrunt" | "sst" => listed("apply destroy deploy", first),
        _ => listed(PUBLISHERS, name) && (says(ACTS) || option("--prod --production")),
    };
    let global = option("-g --global") && says("install i add");
    let installs = match name {
        "sudo" | "doas" => true,
        "npm" | "pnpm" | "yarn" | "bun" => global,
        "pip" | "pip3" | "gem" | "pipx" => first == "install",
        _ => listed(SYSTEM, name) && says("install upgrade remove"),
    };
    let data = lower.contains("dropdatabase")
        || (lower == "drop" && listed("database table schema", &next))
        || (lower == "truncate" && next == "table")
        || listed("flushall flushdb dropdb", &lower)
        || (listed("find xargs", name) && removes)
        || (program.contains('/') && resets_data(program) && !has(program, "test tests spec"))
        || crate::needs::loses_data(name, &said, args);
    match () {
        _ if publishes => Some(Why::Publishes),
        _ if installs => Some(Why::Installs),
        _ if data => Some(Why::Data),
        _ if listed("rm rmdir mv", name) && args.iter().any(outside) => Some(Why::Outside),
        _ => None,
    }
}

/// What a launcher starts: a program with its arguments, or a text for the shell.
pub(crate) enum Inner<'a, 'b> {
    Words(&'a [&'b str]),
    Text,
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
            return Some((Inner::Text, moved));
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
                ("cross-env-shell", [text]) if text.contains(' ') => Some((Inner::Text, false)),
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
            args.get(flags).filter(|_| runs)?;
            Some((Inner::Text, false))
        }
        "firebase" if args.contains(&"emulators:exec") => {
            args.last().filter(|t| **t != "emulators:exec")?;
            Some((Inner::Text, false))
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
    // This is asked a million times for a big repo. The lists are ASCII, so bytes are enough.
    let mut words = list.as_bytes().split(|b| b.is_ascii_whitespace());
    !word.is_empty() && words.any(|w| w == word.as_bytes())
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
    // The name of a hook of git.
    let lower = text.to_ascii_lowercase().replace("pre-push", "");
    if PUBLISH_PARTS.iter().any(|part| lower.contains(part)) || has(text, HARMFUL_WORDS) {
        Err(Why::Publishes)
    } else if lower.contains("install") || lower.contains("copy-bins") {
        Err(Why::Installs)
    } else {
        Ok(())
    }
}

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

/// Why one command of the shell isn't for this computer, if there is a reason.
fn run(words: &[&str], depth: i32) -> Result<(), Why> {
    match strip_keywords(words)? {
        [] => Ok(()),
        // The programs get these variables, so their values have to be there.
        ["export" | "local" | "readonly" | "declare", set @ ..] => {
            let mut set = set.iter().filter_map(|word| assignment(word));
            set.try_for_each(|(name, value)| variable(name, value))
        }
        ["date", args @ ..]
            if args
                .iter()
                .any(|a| a.starts_with(['-']) && a.contains("-s")) =>
        {
            Err(Why::Settings)
        }
        [name, ..] if listed(HARMLESS, name) => Ok(()),
        words => {
            // What a launcher starts, and the launcher itself: `sudo npm test`.
            // Nobody reads a line of this length either.
            if words.len() > MOST_WORDS {
                return Err(Why::Unclear);
            }
            match innermost(words) {
                inner if inner.len() < words.len() => {
                    program(&words[..words.len() - inner.len()], depth)?;
                    program(inner, depth)
                }
                _ => program(words, depth),
            }
        }
    }
}

/// The same for a program that is no part of the shell.
fn program(words: &[&str], depth: i32) -> Result<(), Why> {
    let [first, args @ ..] = words else {
        return Ok(());
    };
    let name = program_name(first);
    let said = plain(args, &["-C", "-R", "--repo", "--prefix", "--filter", "-F"]);
    let command = said.first().copied().unwrap_or("");
    let is = |list: &str| listed(list, command);
    let when = |bad: bool, why: Why| if bad { Err(why) } else { Ok(()) };
    if rewrites(name, args).is_some() {
        return Err(Why::Rewrites);
    }
    if name == "firebase" && command.starts_with("emulators:") {
        return Err(Why::Services);
    }
    // These only look, or work on something local.
    let looks = is("build check types typegen status diff synth lint validate ls package");
    match name {
        _ if listed(INSTALLERS, name) => return Err(Why::Installs),
        _ if listed(SETTINGS, name) => return Err(Why::Settings),
        _ if listed(PUBLISHERS, name) && !looks => return Err(Why::Publishes),
        "git" => git(args)?,
        "npm" | "pnpm" | "yarn" | "bun" => {
            when(
                is("publish unpublish deprecate dist-tag owner access") && !dry_run(args),
                Why::Publishes,
            )?;
            when(is("global link"), Why::Installs)?;
            when(is("login adduser logout token config set"), Why::Settings)?;
            when(is("version"), Why::Repo)?;
        }
        "pip" | "pip3" | "gem" => when(is("install uninstall update"), Why::Installs)?,
        "uv" => when(
            is("pip tool python") && said.get(1) == Some(&"install"),
            Why::Installs,
        )?,
        // Browsers, into the folder of the person, and with an option packages of the system.
        "playwright" | "cypress" => when(command == "install", Why::Installs)?,
        "make" | "gmake" | "ninja" => when(is("install"), Why::Installs)?,
        "bundle" => when(command.is_empty() || command == "install", Why::Installs)?,
        "cargo" => {
            when(is("install binstall uninstall"), Why::Installs)?;
            when(
                is("publish yank owner login release") && !dry_run(args),
                Why::Publishes,
            )?;
        }
        "go" => {
            when(command == "install", Why::Installs)?;
            let sets = args.contains(&"-w") || args.contains(&"-u");
            when(command == "env" && sets, Why::Settings)?;
        }
        "dotnet" => when(
            command == "tool" && !said.contains(&"restore"),
            Why::Installs,
        )?,
        "pre-commit" | "lefthook" | "husky" => when(command == "install", Why::Repo)?,
        "docker" | "podman" => {
            let pushes = args.iter().any(|a| a.starts_with("--push"));
            when(is("push login") || pushes, Why::Publishes)?;
        }
        "terraform" | "tofu" | "terragrunt" => {
            when(
                !is("fmt validate version init plan show output"),
                Why::Publishes,
            )?;
        }
        "helm" => when(!is("lint template version"), Why::Publishes)?,
        "gh" => {
            let acts = "create comment merge close edit review run upload delete";
            let acts = said.get(1).is_some_and(|w| listed(acts, w));
            when(is("release signoff") || acts, Why::Publishes)?;
        }
        "curl" | "wget" => {
            let sends = |a: &&str| {
                let long = [
                    "--data",
                    "--post",
                    "--upload",
                    "--form",
                    "--json",
                    "--request",
                ];
                long.iter().any(|o| a.starts_with(o))
                    || ["-d", "-F", "-T", "-X"].iter().any(|o| a.starts_with(o))
            };
            when(args.iter().any(sends), Why::Publishes)?;
        }
        // `curl ... | sh`
        "bash" | "sh" | "zsh" | "dash" if matches!(command, "" | "$()") => {
            when(!args.contains(&"-c"), Why::Installs)?;
        }
        "rm" | "rmdir" | "mv" | "cp" | "ln" | "tee" | "touch" | "chmod" | "dd" | "truncate"
        | "tar" | "unzip" => {
            let leaves = |a: &&str| paths(a, depth) == Err(Why::Outside);
            return when(args.iter().any(leaves), Why::Outside);
        }
        // What `sed` does with its first argument is no path.
        "sed" => return Ok(()),
        _ => {}
    }
    if listed(CHECK_TOOLS, name) {
        let sends = args.contains(&"--record");
        when(sends, Why::Publishes)?;
    } else {
        says_harm(name, first, args)?;
    }
    for arg in args {
        // `//web:test` is a target of Bazel, and `cmake ..` only reads that folder.
        let no_path = (name.starts_with("bazel") && arg.starts_with("//"))
            || (name == "cmake" && *arg == "..");
        // What the shell works out is no reason of its own.
        if !no_path && paths(arg, depth) == Err(Why::Outside) {
            return Err(Why::Outside);
        }
    }
    places(name, args)
}

/// An error for a word that says that something is published or installed: `npm run deploy`,
/// `./scripts/publish.sh`. Some say it and mean something else.
fn says_harm(name: &str, program: &str, args: &[&str]) -> Result<(), Why> {
    harmful(program)?;
    let first = args.iter().position(|a| !a.starts_with('-'));
    for (i, arg) in args.iter().enumerate() {
        let before = i.checked_sub(1).map_or("", |i| args[i]);
        let value = arg.split_once('=').map_or(*arg, |(_, value)| value);
        let release = ["release", "relwithdebinfo", "minsizerel"]
            .contains(&value.to_ascii_lowercase().as_str());
        let excused = match name {
            // A build with optimizations.
            "cargo" => {
                *arg == "--release" || (release && arg.contains("profile")) || before == "--profile"
            }
            "dotnet" | "swift" => {
                release
                    && (arg.contains('=')
                        || before.starts_with("-c")
                        || before == "--configuration")
            }
            "cmake" | "ctest" => release,
            // Django looks at its settings.
            "manage.py" => *arg == "--deploy",
            // Into the database of the settings, which has a reason of its own.
            "prisma" | "drizzle-kit" => *arg == "push",
            // It only reads the chart, whose folder is often called `deploy`.
            "helm" => !arg.starts_with('-'),
            // `npm ci`, `composer install`: into the project. Other installs have their rule.
            _ => first == Some(i) && listed("install i sync clean-install", arg),
        };
        let excused = excused || (dry_run(args) && arg.contains("publish"));
        if !excused {
            harmful(arg)?;
        }
    }
    Ok(())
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

#[cfg(test)]
mod tests {
    use std::path::Path;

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
            let not_here = judge(text, None).unwrap_err();
            assert_eq!(not_here.why, Why::Rewrites, "{text}");
            assert_eq!(not_here.check.as_deref(), form, "{text}");
            // The form itself may run here.
            if let Some(form) = form {
                assert!(judge(form, None).is_ok(), "{form}");
            }
        }
    }

    /// Checks and what comes with them. Whether they run unasked is up to [`crate::known`].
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

    /// Does not run here unasked, and says why.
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
            // They do no harm, but preci can't tell, and then it's careful.
            Why::Publishes,
            &[
                "echo 'a & npm publish'",
                "npm test # x & npm publish",
                "echo \"a\\\" & npm publish\"",
                "echo \"$(echo \"a & npm publish\")\"",
            ],
        ),
        (
            // Text for which `cmd` and `sh` differ.
            Why::Shell,
            &["echo a\\&b", "pytest --junitxml=%USERPROFILE%/x.xml"],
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
    fn a_check_has_no_reason_against_it() {
        let held = HERE.iter().filter_map(|t| judge(t, None).err());
        assert_eq!(held.collect::<Vec<_>>(), []);
    }

    #[test]
    fn the_rest_is_never_known_and_most_of_it_has_a_reason() {
        let mut wrong = vec![];
        for (why, texts) in NOT_HERE {
            for text in *texts {
                if crate::known::step(Path::new("no-such-folder"), None, text).is_some() {
                    wrong.push((text, "runs unasked", why));
                }
                let anywhere = harm_anywhere(text, &[]).map(|(why, _)| why);
                let got = anywhere.map_or_else(|| judge(text, None).map_err(|n| n.why), Err);
                if got != Err(*why) && *why != Why::Unclear {
                    wrong.push((text, got.map_or_else(|w| w.text(), |()| "no reason"), why));
                }
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    #[test]
    fn the_reason_names_the_command() {
        let got = judge("npm ci\nnpm test\nnpm publish --tag next", None).unwrap_err();
        assert_eq!(got.line, "npm publish --tag next");
    }

    #[test]
    fn a_check_in_a_step_that_also_does_something_else_is_named() {
        let check = |text| judge(text, None).unwrap_err().check;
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
}
