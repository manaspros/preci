//! The tools whose failures can be compared with the base. Each of them lists all that it found, with
//! a file, a rule and a message, and what it finds in one file doesn't hide what is in another.
//!
//! Everything here answers "yes" or a reason. With any doubt there is a reason, and the push is held.
//! The formats are those of recorded output: `tests/known_tools/`.

use std::path::{Component, Path, PathBuf};
use std::sync::LazyLock;

use preci_core::config::{CheckDef, CheckKind, ReportFormat, ReportSpec};
use regex::Regex;

use crate::prep::{self, script_of, tool_stem};

/// One finding of a tool.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Finding {
    /// From the root of the repo, with `/`.
    pub file: String,
    pub line: Option<u32>,
    /// Where the tool says it. `None`: it gives none.
    pub column: Option<u32>,
    /// `line` counts in a part of the file only.
    pub in_cell: bool,
    /// The rule and the whole message.
    pub what: String,
}

pub(crate) struct Tool {
    pub name: &'static str,
    /// It only says that a file is not formatted, so an old file stays old when the push edits it.
    pub whole_files: bool,
    /// What the command starts with.
    words: &'static [&'static str],
    /// One of these has to be there.
    needs: &'static [&'static str],
    flags: &'static [&'static str],
    /// Flags with a value.
    values: &'static [&'static str],
    /// Those of `values` that name a file with settings.
    settings: &'static [&'static str],
    /// Flags with a known reason why they rule the tool out.
    refused: &'static [(&'static str, &'static str)],
    /// The npm package that the program is in. `None`: a program from the `PATH`.
    pub package: Option<&'static str>,
    /// How it ends when it found something.
    exits: &'static [i32],
    is_settings: fn(&str) -> bool,
    read: fn(&Output) -> Result<Vec<Finding>, String>,
}

const FIXES: &str = "it changes files";
const SAVES: &str = "it keeps a cache, which can be in the installed packages";
const COUNTS: &str = "with it, warnings count as well";

/// All of them. Not here, because their output can leave something out: golangci-lint (it stops at 50
/// findings of a linter and 3 of the same text), mypy (its packages can come from any Python),
/// clippy and other compilers (they stop at the first broken crate).
static TOOLS: [Tool; 5] = [
    Tool {
        name: "eslint",
        whole_files: false,
        words: &["eslint"],
        needs: &[],
        flags: &[
            "--quiet",
            "--no-inline-config",
            "--no-warn-ignored",
            "--no-error-on-unmatched-pattern",
            "--no-eslintrc",
        ],
        values: &[
            "--ext",
            "-c",
            "--config",
            "--ignore-path",
            "--ignore-pattern",
        ],
        settings: &["-c", "--config", "--ignore-path"],
        refused: &[
            ("--max-warnings", COUNTS),
            ("--fix", FIXES),
            ("--cache", SAVES),
        ],
        package: Some("eslint"),
        exits: &[1],
        is_settings: |name| {
            name.starts_with("eslint.config.")
                || name.starts_with(".eslintrc")
                || name == ".eslintignore"
                || prettier_settings(name)
        },
        read: eslint,
    },
    Tool {
        name: "prettier",
        whole_files: true,
        words: &["prettier"],
        needs: &["--check", "-c"],
        flags: &[
            "--check",
            "-c",
            "--ignore-unknown",
            "-u",
            "--no-error-on-unmatched-pattern",
        ],
        values: &["--config", "--ignore-path"],
        settings: &["--config", "--ignore-path"],
        refused: &[("--write", FIXES), ("-w", FIXES), ("--cache", SAVES)],
        package: Some("prettier"),
        exits: &[1],
        is_settings: prettier_settings,
        read: prettier,
    },
    Tool {
        name: "tsc",
        whole_files: false,
        words: &["tsc"],
        needs: &[],
        flags: &["--noEmit", "--strict", "--skipLibCheck"],
        values: &["-p", "--project", "--pretty"],
        settings: &["-p", "--project"],
        refused: &[
            ("-b", "it stops at the first project with an error"),
            ("--build", "it stops at the first project with an error"),
        ],
        package: Some("typescript"),
        exits: &[1, 2],
        // A tsconfig can extend a file of any name.
        is_settings: |name| name.ends_with(".json") || name.ends_with(".jsonc"),
        read: tsc,
    },
    Tool {
        name: "ruff check",
        whole_files: false,
        words: &["ruff", "check"],
        needs: &[],
        flags: &[
            "--preview",
            "--no-cache",
            "--force-exclude",
            "--quiet",
            "-q",
        ],
        values: &[
            "--select",
            "--ignore",
            "--extend-select",
            "--extend-ignore",
            "--config",
            "--line-length",
            "--target-version",
            "--exclude",
        ],
        settings: &["--config"],
        refused: &[("--fix", FIXES), ("--unsafe-fixes", FIXES)],
        package: None,
        exits: &[1],
        is_settings: ruff_settings,
        read: ruff_check,
    },
    Tool {
        name: "ruff format",
        whole_files: true,
        words: &["ruff", "format"],
        needs: &["--check"],
        flags: &["--check", "--preview", "--no-cache", "--force-exclude"],
        values: &["--config", "--line-length", "--target-version", "--exclude"],
        settings: &["--config"],
        refused: &[],
        package: None,
        exits: &[1],
        is_settings: ruff_settings,
        read: ruff_format,
    },
];

fn prettier_settings(name: &str) -> bool {
    name.starts_with(".prettierrc")
        || name.starts_with("prettier.config.")
        || [".prettierignore", ".editorconfig", ".gitignore"].contains(&name)
}

fn ruff_settings(name: &str) -> bool {
    name.ends_with(".toml") || name == ".gitignore"
}

/// A check that runs one of the tools and nothing else.
#[derive(Clone)]
pub(crate) struct Known {
    pub tool: &'static Tool,
    /// What is behind the words of the tool.
    pub args: Vec<String>,
    /// Files with settings that the command names, from the root of the repo.
    named: Vec<String>,
    /// npm and the like print lines of their own.
    managed: bool,
}

/// `None`: the check runs something else.
pub(crate) fn known(root: &Path, def: &CheckDef) -> Option<Result<Known, String>> {
    if matches!(
        def.kind,
        CheckKind::Test | CheckKind::Build | CheckKind::Eval
    ) {
        return None;
    }
    let argv = one_command(def)?;
    let cwd = prep::cwd_of(root, def);
    let (words, managed) = match script_of(&cwd, &argv) {
        Some(script) => {
            let mut words = script.tokens;
            match script.after.split_first() {
                None => {}
                Some((dashes, rest)) if dashes == "--" => words.extend(rest.iter().cloned()),
                Some(_) if script.manager != "npm" => words.extend(script.after.iter().cloned()),
                // For npm itself.
                Some(_) => return None,
            }
            (words, true)
        }
        None => (argv.clone(), false),
    };
    let (words, installed) = without_runner(&words);
    let tool = TOOLS.iter().find(|t| {
        words.first().is_some_and(|w| tool_stem(w) == t.words[0])
            && words
                .get(1..t.words.len())
                .is_some_and(|w| w == &t.words[1..])
    })?;
    if managed && let Some(more) = around_the_script(&cwd, &argv) {
        return Some(Err(format!("`{more}` runs as well")));
    }
    if tool.package.is_none() && (installed || words[0].contains(['/', '\\'])) {
        return None;
    }
    if tool.package.is_some() && !installed && !managed {
        return Some(Err(format!(
            "`{}` is not started from the packages of the repo",
            tool.words[0]
        )));
    }
    Some(
        arguments(tool, &words[tool.words.len()..]).and_then(|named| {
            let dir = def.cwd.as_deref().unwrap_or(Path::new(""));
            let named = named.iter().map(|file| {
                let file = in_repo(root, &root.join(dir).join(file).to_string_lossy());
                file.ok_or_else(|| "its settings are not in the repo".to_string())
            });
            Ok(Known {
                tool,
                args: words[tool.words.len()..].to_vec(),
                named: named.collect::<Result<_, _>>()?,
                managed,
            })
        }),
    )
}

/// The words of a command without anything that a shell would do.
fn one_command(def: &CheckDef) -> Option<Vec<String>> {
    if !def.shell {
        return Some(def.run.clone());
    }
    let [line] = &def.run[..] else { return None };
    let line = line.trim();
    if line.contains([
        '&', '|', ';', '<', '>', '$', '`', '(', ')', '"', '\'', '\\', '\n', '#', '=', '*', '?',
        '~', '{',
    ]) {
        return None;
    }
    Some(line.split_whitespace().map(str::to_string).collect())
}

/// The command behind `npx` and the like, and whether it comes from the packages of the repo.
fn without_runner(words: &[String]) -> (&[String], bool) {
    let word = |at: usize| words.get(at).map_or("", |w| tool_stem(w));
    let at = match (word(0), word(1)) {
        ("npx", "--no-install" | "--no") | ("pnpm", "exec") => 2,
        ("npx" | "bunx", _) => 1,
        _ => {
            let folder = words.first().map(|w| w.replace('\\', "/"));
            let folder = folder
                .as_deref()
                .and_then(|w| w.rsplit_once('/'))
                .map(|(dir, _)| dir);
            return (
                words,
                folder.is_some_and(|dir| dir.trim_start_matches("./") == "node_modules/.bin"),
            );
        }
    };
    (&words[at.min(words.len())..], true)
}

/// `prelint` and `postlint` run around `lint` without being named anywhere.
fn around_the_script(cwd: &Path, argv: &[String]) -> Option<String> {
    let name = match argv.get(1)?.as_str() {
        "run" | "run-script" => argv.get(2)?.as_str(),
        _ => "test",
    };
    let text = std::fs::read_to_string(cwd.join("package.json")).ok()?;
    let json: serde_json::Value = serde_json::from_str(&text).ok()?;
    let around = ["pre", "post"].map(|when| format!("{when}{name}"));
    around
        .into_iter()
        .find(|script| json["scripts"].get(script).is_some())
}

/// Checks all flags. Returns the files with settings that they name.
fn arguments(tool: &Tool, args: &[String]) -> Result<Vec<String>, String> {
    let mut named = Vec::new();
    let mut needed = tool.needs.is_empty();
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        if arg == "--" {
            break;
        }
        if arg.starts_with('@') {
            return Err(format!("preci doesn't read `{arg}`"));
        }
        if !arg.starts_with('-') {
            continue;
        }
        let (flag, value) = match arg.split_once('=') {
            Some((flag, value)) => (flag, Some(value.to_string())),
            None => (arg.as_str(), None),
        };
        needed |= tool.needs.contains(&flag);
        if let Some((_, why)) = tool
            .refused
            .iter()
            .find(|(name, _)| flag == *name || flag.starts_with(&format!("{name}-")))
        {
            return Err(format!("the command has `{flag}`: {why}"));
        }
        if tool.flags.contains(&flag) && value.is_none() {
            continue;
        }
        if !tool.values.contains(&flag) {
            return Err(format!(
                "preci doesn't know what `{flag}` changes in its output"
            ));
        }
        let value = value.or_else(|| args.next().cloned()).unwrap_or_default();
        if tool.settings.contains(&flag) {
            named.push(value);
        }
    }
    match needed {
        true => Ok(named),
        false => Err(format!("the command has no `{}`", tool.needs[0])),
    }
}

/// Settings in code that bring in files of the repo, whose changes nobody would see.
static OWN_CODE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?:\bfrom|\bimport|\brequire|\bextends|\bplugins|\bparser)\b[^;\n]*?["'`]\.{1,2}/"#,
    )
    .expect("own code pattern")
});

impl Known {
    /// Whether `file`, a path from the root of the repo, can change what the tool looks for.
    pub fn is_settings(&self, file: &str) -> bool {
        let name = file.rsplit('/').next().unwrap_or(file);
        self.named
            .iter()
            .any(|n| n == file || Path::new(file).starts_with(n))
            || (self.tool.is_settings)(name)
    }

    /// Why the settings among `files` can't be trusted to be the same on both sides.
    pub fn unclear_settings(&self, root: &Path, files: &[String]) -> Option<String> {
        if !matches!(self.tool.name, "eslint" | "prettier") {
            return None;
        }
        files
            .iter()
            .filter(|f| self.is_settings(f))
            .find_map(|file| {
                let ends = |all: &[&str]| all.iter().any(|end| file.ends_with(end));
                // ESLint loads these with a helper that can write into `node_modules`.
                if ends(&[".ts", ".mts", ".cts"]) {
                    return Some(format!("{file} has to be compiled first"));
                }
                let text = std::fs::read_to_string(root.join(file)).unwrap_or_default();
                OWN_CODE
                    .is_match(&text)
                    .then(|| format!("{file} uses other files of the repo"))
            })
    }

    /// All that the tool found, or why its output can't be trusted to hold all of it.
    pub fn read(&self, run: &Run) -> Result<Vec<Finding>, String> {
        if !run
            .exit_code
            .is_some_and(|code| self.tool.exits.contains(&code))
        {
            return Err(match run.exit_code {
                Some(code) => format!("{} stopped with exit code {code}", self.tool.name),
                None => format!("{} was stopped", self.tool.name),
            });
        }
        let log = std::fs::read(run.log).map_err(|e| format!("its output can't be read ({e})"))?;
        let log = String::from_utf8(log).map_err(|_| "its output is not plain text".to_string())?;
        let log = preci_digest::without_colors(&log);
        let lines: Vec<&str> = log
            .lines()
            .map(str::trim_end)
            .filter(|l| !l.is_empty())
            .collect();
        let lines = match self.managed {
            true => lines.into_iter().filter(|l| !MANAGER.is_match(l)).collect(),
            // `npx` alone only tells of updates of npm.
            false => (lines.into_iter().filter(|l| !l.starts_with("npm notice"))).collect(),
        };
        let report = run.report.map(|(spec, path)| (&spec.format, path));
        let output = Output {
            root: run.root,
            cwd: run.cwd,
            lines,
            report,
        };
        let found = (self.tool.read)(&output)?;
        match found.is_empty() {
            true => Err("it failed without a finding".into()),
            false => Ok(found),
        }
    }
}

/// What npm, pnpm and yarn print around a script.
static MANAGER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(?:> .*|npm notice.*|\s*ELIFECYCLE\s+Command failed with exit code \d+\.|yarn run v[\d.]+|\$ .*|error Command failed with exit code \d+\.|info Visit https://yarnpkg\.com/\S+ for documentation about this command\.)$",
    )
    .expect("manager pattern")
});

/// Where a run of the check left its output.
pub(crate) struct Run<'a> {
    pub root: &'a Path,
    pub cwd: &'a Path,
    pub exit_code: Option<i32>,
    pub log: &'a Path,
    pub report: Option<(&'a ReportSpec, &'a Path)>,
}

struct Output<'a> {
    root: &'a Path,
    cwd: &'a Path,
    lines: Vec<&'a str>,
    report: Option<(&'a ReportFormat, &'a Path)>,
}

fn unknown_line(line: &str) -> String {
    let short: String = line.chars().take(120).collect();
    format!("preci doesn't understand this line of its output: {short}")
}

fn stopped(what: &str) -> String {
    format!("it stopped early ({what}), so it can hide other findings")
}

impl Output<'_> {
    fn finding(&self, file: &str, line: Option<u32>, what: String) -> Result<Finding, String> {
        let file = in_repo(self.root, &self.cwd.join(file).to_string_lossy())
            .ok_or_else(|| format!("it found something outside of the repo, in {file}"))?;
        // The folder of the run is no part of the message.
        let real = self.root.canonicalize().ok();
        let mut forms: Vec<String> = Vec::new();
        for root in [Some(self.root.to_path_buf()), real].into_iter().flatten() {
            let root = root.to_string_lossy();
            let root = root.strip_prefix(r"\\?\").unwrap_or(&root);
            forms.extend([root.replace('\\', "/"), root.replace('/', "\\")]);
        }
        // The longer one first: one can be a part of the other.
        forms.sort_by_key(|form| std::cmp::Reverse(form.len()));
        let what = forms
            .iter()
            .fold(what, |what, root| what.replace(root.as_str(), ""));
        Ok(Finding {
            file,
            line,
            column: None,
            what,
            in_cell: false,
        })
    }

    /// The report, for a tool that then prints nothing.
    fn json(&self, format: &ReportFormat) -> Result<Vec<serde_json::Value>, String> {
        if let Some(line) = self.lines.first() {
            return Err(unknown_line(line));
        }
        let path = self
            .report
            .filter(|(f, _)| *f == format)
            .map(|(_, path)| path);
        let bytes = path
            .and_then(|path| std::fs::read(path).ok())
            .ok_or("it left no report")?;
        serde_json::from_slice(&bytes).map_err(|e| format!("its report can't be read ({e})"))
    }
}

/// `path` from `root`, with `/`. `None` when it is somewhere else. A tool may name a folder that is
/// reached through a link by its real path, such as `/private/var` for `/var` on macOS, or the other
/// way around.
pub(crate) fn in_repo(root: &Path, path: &str) -> Option<String> {
    below_as_written(root, path).or_else(|| {
        let real = preci_core::paths::strip_root(path, root)?;
        below_as_written(Path::new(""), &real)
    })
}

fn below_as_written(root: &Path, path: &str) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    let clean = |path: &str| {
        let mut parts: Vec<String> = Vec::new();
        for part in Path::new(&path.replace('\\', "/")).components() {
            match part {
                Component::CurDir => {}
                Component::ParentDir => {
                    parts.pop()?;
                }
                other => parts.push(other.as_os_str().to_string_lossy().into_owned()),
            }
        }
        Some(parts)
    };
    let root = clean(&root.to_string_lossy())?;
    let path = clean(path)?;
    let same = |a: &String, b: &String| match cfg!(windows) {
        true => a.eq_ignore_ascii_case(b),
        false => a == b,
    };
    if path.len() <= root.len() || !root.iter().zip(&path).all(|(a, b)| same(a, b)) {
        return None;
    }
    parts.extend(path.into_iter().skip(root.len()));
    Some(parts.join("/"))
}

fn number(value: &serde_json::Value) -> Option<u32> {
    value.as_u64().and_then(|n| u32::try_from(n).ok())
}

/// Rules that look at one file only. What others say can change with a file that is not in the
/// commit, such as generated types, and then the base says nothing about this change.
const ONE_FILE: [&str; 8] = [
    "@stylistic/",
    "@typescript-eslint/",
    "jsx-a11y/",
    "prettier/",
    "react/",
    "react-hooks/",
    "simple-import-sort/",
    "unicorn/",
];

/// The rules of `@typescript-eslint/eslint-plugin` 8.77.0 with `requiresTypeChecking`.
const TYPED: &str = "await-thenable consistent-return consistent-type-exports dot-notation naming-convention no-array-delete no-base-to-string no-confusing-void-expression no-deprecated no-duplicate-type-constituents no-floating-promises no-for-in-array no-generated-empty-object-type no-implied-eval no-meaningless-void-operator no-misused-promises no-misused-spread no-mixed-enums no-redundant-type-constituents no-unnecessary-boolean-literal-compare no-unnecessary-condition no-unnecessary-qualifier no-unnecessary-template-expression no-unnecessary-type-arguments no-unnecessary-type-assertion no-unnecessary-type-conversion no-unnecessary-type-parameters no-unsafe-argument no-unsafe-assignment no-unsafe-call no-unsafe-class-instance-assignment no-unsafe-enum-assignment no-unsafe-enum-comparison no-unsafe-member-access no-unsafe-operand no-unsafe-return no-unsafe-type-assertion no-unsafe-unary-minus no-unused-destructure-type-properties no-useless-default-assignment non-nullable-type-assertion-style only-throw-error prefer-destructuring prefer-find prefer-includes prefer-nullish-coalescing prefer-optional-chain prefer-promise-reject-errors prefer-readonly prefer-readonly-parameter-types prefer-reduce-type-parameter prefer-regexp-exec prefer-return-this-type prefer-string-starts-ends-with promise-function-async related-getter-setter-pairs require-array-sort-compare require-await restrict-plus-operands restrict-template-expressions return-await strict-boolean-expressions strict-void-return switch-exhaustiveness-check unbound-method use-unknown-in-catch-callback-variable";

fn eslint(out: &Output) -> Result<Vec<Finding>, String> {
    let mut found = Vec::new();
    for file in out.json(&ReportFormat::EslintJson)? {
        let path = file["filePath"]
            .as_str()
            .ok_or("its report has no file names")?;
        for message in file["messages"]
            .as_array()
            .ok_or("its report has no messages")?
        {
            // A warning doesn't make it fail.
            if message["severity"] == 1 {
                continue;
            }
            let text = message["message"].as_str().unwrap_or_default();
            if message["fatal"] == true {
                return Err(stopped(text));
            }
            let rule = message["ruleId"]
                .as_str()
                .ok_or_else(|| format!("a finding has no rule: {text}"))?;
            let typed = rule
                .strip_prefix("@typescript-eslint/")
                .is_some_and(|r| TYPED.split(' ').any(|t| t == r));
            if typed || (rule.contains('/') && !ONE_FILE.iter().any(|p| rule.starts_with(p))) {
                return Err(format!(
                    "`{rule}` can depend on files that are not in the commit"
                ));
            }
            let mut finding =
                out.finding(path, number(&message["line"]), format!("{rule}: {text}"))?;
            finding.column = number(&message["column"]);
            found.push(finding);
        }
    }
    Ok(found)
}

fn prettier(out: &Output) -> Result<Vec<Finding>, String> {
    let mut found = Vec::new();
    let mut ended = false;
    for line in &out.lines {
        if let Some(error) = line.strip_prefix("[error] ") {
            return Err(stopped(error));
        }
        let file = line.strip_prefix("[warn] ");
        if *line == "Checking formatting..." {
            continue;
        }
        if file.is_some_and(|f| f.starts_with("Code style issues found in ")) {
            ended = true;
            continue;
        }
        let file = file
            .filter(|f| out.cwd.join(f).is_file())
            .ok_or_else(|| unknown_line(line))?;
        found.push(out.finding(file, None, "not formatted".into())?);
    }
    match ended {
        true => Ok(found),
        false => Err(stopped("it didn't get to its last line")),
    }
}

static TSC_LINE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?P<file>[^\s(].*?)\((?P<line>\d+),(?P<column>\d+)\): error TS(?P<code>\d+): (?P<text>.*)$")
        .expect("tsc pattern")
});
static CUT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\.\.\. \d+ more|\.\.\.$").expect("cut pattern"));

fn tsc(out: &Output) -> Result<Vec<Finding>, String> {
    // The file, the place and the code of a finding, and its text, which can go on for some lines.
    type Place = (Option<u32>, Option<u32>);
    let mut open: Vec<(String, Place, u32, String)> = Vec::new();
    for line in &out.lines {
        if let Some(parts) = TSC_LINE.captures(line) {
            let code = parts["code"].parse().unwrap_or(0);
            open.push((
                parts["file"].to_string(),
                (parts["line"].parse().ok(), parts["column"].parse().ok()),
                code,
                parts["text"].to_string(),
            ));
        } else if let Some(last) = open.last_mut().filter(|_| line.starts_with("  ")) {
            last.3.push('\n');
            last.3.push_str(line);
        } else if line.starts_with("error TS") {
            return Err(stopped(line));
        } else {
            return Err(unknown_line(line));
        }
    }
    let mut found = Vec::new();
    for (file, (line, column), code, text) in open {
        match code {
            2307 | 2688 | 2732 | 2792 | 7016 => {
                return Err(format!(
                    "it can't find a module, and that can be missing only here (TS{code})"
                ));
            }
            2000..=2999 | 7000..=7999 | 6133 | 6192 | 6196 | 6198 | 18046..=18050 => {}
            // Such as a syntax error: then it doesn't look at types at all.
            _ => return Err(stopped(&format!("TS{code}: {text}"))),
        }
        if CUT.is_match(&text) {
            return Err("it shortens a message".into());
        }
        let mut finding = out.finding(&file, line, format!("TS{code}: {text}"))?;
        finding.column = column;
        found.push(finding);
    }
    Ok(found)
}

fn ruff_check(out: &Output) -> Result<Vec<Finding>, String> {
    let mut found = Vec::new();
    for one in out.json(&ReportFormat::RuffJson)? {
        let text = one["message"].as_str().unwrap_or_default();
        let rule = match one["code"].as_str() {
            None | Some("E902" | "E999" | "invalid-syntax") => return Err(stopped(text)),
            // They ask which modules there are.
            Some(rule @ ("I001" | "I002" | "INP001")) => {
                return Err(format!(
                    "`{rule}` can depend on files that are not in the commit"
                ));
            }
            Some(rule) => rule,
        };
        let file = one["filename"]
            .as_str()
            .ok_or("its report has no file names")?;
        let mut finding = out.finding(
            file,
            number(&one["location"]["row"]),
            format!("{rule}: {text}"),
        )?;
        finding.column = number(&one["location"]["column"]);
        // In a notebook, the row is one in a cell.
        finding.in_cell = !one["cell"].is_null();
        found.push(finding);
    }
    Ok(found)
}

static REFORMATTED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\d+ files? would be reformatted(?:, \d+ files? already formatted)?$")
        .expect("ruff pattern")
});

fn ruff_format(out: &Output) -> Result<Vec<Finding>, String> {
    let mut found = Vec::new();
    let mut ended = false;
    for line in &out.lines {
        if let Some(file) = line.strip_prefix("Would reformat: ") {
            found.push(out.finding(file, None, "not formatted".into())?);
        } else if line.starts_with("error: ") {
            return Err(stopped(line));
        } else if REFORMATTED.is_match(line) {
            ended = true;
        } else {
            return Err(unknown_line(line));
        }
    }
    match ended {
        true => Ok(found),
        false => Err(stopped("it didn't get to its last line")),
    }
}

/// The part of the installed packages that is really a folder of the repo. On the base, such a package
/// would be the one of this change.
pub(crate) fn package_in_repo(root: &Path) -> Result<Option<String>, String> {
    let packages = root.join("node_modules");
    let fails = |e: std::io::Error| format!("the installed packages can't be read ({e})");
    let real_root = std::fs::canonicalize(root).map_err(fails)?;
    let real_packages = std::fs::canonicalize(&packages).map_err(fails)?;
    let mut folders = vec![packages.clone()];
    let store = packages.join(".pnpm");
    for entry in std::fs::read_dir(&store).into_iter().flatten().flatten() {
        folders.push(match entry.file_name() == "node_modules" {
            true => entry.path(),
            false => entry.path().join("node_modules"),
        });
    }
    while let Some(folder) = folders.pop() {
        let Ok(entries) = std::fs::read_dir(&folder) else {
            continue;
        };
        for entry in entries {
            let entry = entry.map_err(fails)?;
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            let is_link = is_link(&path);
            if name.starts_with('@') && !is_link {
                folders.push(path);
                continue;
            }
            if !is_link || name == ".bin" {
                continue;
            }
            // A link to nothing is no package either.
            let Ok(target) = std::fs::canonicalize(&path) else {
                continue;
            };
            if target.starts_with(&real_root) && !target.starts_with(&real_packages) {
                let shown = path.strip_prefix(&packages).unwrap_or(&path);
                return Ok(Some(shown.to_string_lossy().replace('\\', "/")));
            }
        }
    }
    Ok(None)
}

/// Junctions are links too, and Rust calls them so.
fn is_link(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink())
        || std::fs::read_link(path).is_ok()
}

/// A folder between the check and the root with packages of its own, which are not there on the base.
pub(crate) fn nested_packages(root: &Path, cwd: &Path) -> Option<PathBuf> {
    let mut dir = cwd;
    while dir != root && dir.starts_with(root) {
        if dir.join("node_modules").exists() {
            return Some(dir.strip_prefix(root).unwrap_or(dir).to_path_buf());
        }
        dir = dir.parent()?;
    }
    None
}

#[cfg(test)]
mod tests;
