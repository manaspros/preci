//! The outputs in `tests/known_tools/` are recorded: ESLint 9.39.5, Prettier 3.10.3, TypeScript 5.9.3,
//! Ruff 0.12.7, and npm 11.5.1, pnpm 9 and Yarn 1.22.22 around `tsc`. `@ROOT@` stands for the folder.

use preci_core::config::parse_config;

use super::*;

struct Repo(tempfile::TempDir);

impl Repo {
    fn new() -> Repo {
        let repo = Repo(tempfile::tempdir().unwrap());
        for file in [
            "src/one.js",
            "src/two.ts",
            "bad2/parse.js",
            "py/a.py",
            "py/t.py",
        ] {
            repo.write(file, "");
        }
        repo
    }

    fn root(&self) -> &Path {
        self.0.path()
    }

    fn write(&self, file: &str, text: &str) {
        let path = self.root().join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn known(&self, check: &str) -> Option<Result<Known, String>> {
        let config = parse_config(&format!("checks:\n  c: {{ {check} }}\n")).unwrap();
        known(self.root(), &config.checks["c"])
    }

    /// What `check` found when it left `output`.
    fn read(&self, check: &str, exit_code: i32, output: &str) -> Result<Vec<Finding>, String> {
        let known = self.known(check).expect("a known tool")?;
        let root = self.root().to_string_lossy();
        let json = output.trim_start().starts_with('[') && output.contains("\"message");
        let root = match json {
            true => root.replace('\\', "\\\\"),
            false => root.into_owned(),
        };
        let output = output.replace("@ROOT@", &root).replace("\\\\", "/");
        let log = self.root().join("log.txt");
        let path = self.root().join("report.json");
        std::fs::write(&log, if json { "" } else { &output }).unwrap();
        std::fs::write(&path, &output).unwrap();
        let format = match known.tool.name {
            "eslint" => ReportFormat::EslintJson,
            _ => ReportFormat::RuffJson,
        };
        let spec = ReportSpec {
            format,
            path: path.clone(),
        };
        known.read(&Run {
            root: self.root(),
            cwd: self.root(),
            exit_code: Some(exit_code),
            log: &log,
            report: json.then_some((&spec, path.as_path())),
        })
    }
}

macro_rules! recorded {
    ($name:literal) => {
        include_str!(concat!("../../../tests/known_tools/", $name))
    };
}

const ESLINT: &str = "run: [npx, eslint, src]";
const PRETTIER: &str = "run: [npx, prettier, --check, src]";
const TSC: &str = "run: [npx, tsc, --noEmit]";
const RUFF: &str = "run: [ruff, check, .]";
const RUFF_FORMAT: &str = "run: [ruff, format, --check, .]";

fn shown(found: &[Finding]) -> Vec<String> {
    let line = |f: &Finding| f.line.map_or_else(String::new, |l| format!(":{l}"));
    found
        .iter()
        .map(|f| format!("{}{} {}", f.file, line(f), f.what))
        .collect()
}

#[test]
fn every_finding_of_a_recorded_output_is_read() {
    let repo = Repo::new();
    let found = repo.read(ESLINT, 1, recorded!("eslint.json")).unwrap();
    assert_eq!(
        shown(&found),
        [
            "src/one.js:1 no-unused-vars: 'a' is assigned a value but never used.",
            "src/one.js:2 no-unused-vars: 'b' is assigned a value but never used.",
            "src/one.js:5 no-undef: 'console' is not defined.",
        ],
        "the warning is left out"
    );
    let found = repo.read(PRETTIER, 1, recorded!("prettier.txt")).unwrap();
    assert_eq!(
        shown(&found),
        ["src/one.js not formatted", "src/two.ts not formatted"]
    );
    let found = repo
        .read(PRETTIER, 1, recorded!("prettier-one.txt"))
        .unwrap();
    assert_eq!(shown(&found), ["src/one.js not formatted"]);
    let found = repo.read(RUFF, 1, recorded!("ruff.json")).unwrap();
    assert_eq!(
        shown(&found),
        [
            "py/a.py:1 F401: `os` imported but unused",
            "py/a.py:3 F821: Undefined name `y`"
        ]
    );
    let found = repo
        .read(RUFF_FORMAT, 1, recorded!("ruff-format.txt"))
        .unwrap();
    assert_eq!(
        shown(&found),
        ["py/a.py not formatted", "py/t.py not formatted"]
    );
    let found = repo
        .read(RUFF_FORMAT, 1, recorded!("ruff-format-one.txt"))
        .unwrap();
    assert_eq!(shown(&found), ["py/a.py not formatted"]);

    let found = repo.read(TSC, 2, recorded!("tsc.txt")).unwrap();
    assert_eq!(found.len(), 5);
    assert_eq!(
        found[1].what,
        "TS2322: Type '(x: string) => void' is not assignable to type '(x: number) => void'.\n  Types of parameters 'x' and 'x' are incompatible.\n    Type 'number' is not assignable to type 'string'."
    );
    assert_eq!(
        shown(&found[4..]),
        ["src/two.ts:6 TS2554: Expected 2 arguments, but got 1."]
    );
}

#[test]
fn a_tool_that_stopped_early_proves_nothing() {
    let repo = Repo::new();
    for (check, exit, output, why) in [
        (
            ESLINT,
            1,
            recorded!("eslint-fatal.json"),
            "stopped early (Parsing error",
        ),
        (ESLINT, 2, recorded!("eslint-missing.txt"), "exit code 2"),
        (PRETTIER, 2, recorded!("prettier-error.txt"), "exit code 2"),
        // Without the exit code the text has to say it.
        (
            PRETTIER,
            1,
            recorded!("prettier-error.txt"),
            "stopped early",
        ),
        (
            PRETTIER,
            1,
            "Checking formatting...\n[warn] src/one.js\n",
            "last line",
        ),
        (TSC, 2, recorded!("tsc-syntax.txt"), "stopped early (TS1109"),
        (
            TSC,
            1,
            recorded!("tsc-config.txt"),
            "stopped early (error TS5058",
        ),
        (TSC, 2, recorded!("tsc-module.txt"), "can't find a module"),
        (RUFF, 1, recorded!("ruff-syntax.json"), "stopped early"),
        (
            RUFF_FORMAT,
            2,
            recorded!("ruff-format-error.txt"),
            "exit code 2",
        ),
        (
            RUFF_FORMAT,
            1,
            recorded!("ruff-format-error.txt"),
            "stopped early",
        ),
    ] {
        let said = repo.read(check, exit, output).unwrap_err();
        assert!(said.contains(why), "{check}: {said}");
    }
}

#[test]
fn a_line_that_nobody_understands_proves_nothing() {
    let repo = Repo::new();
    for (check, exit, output) in [
        (PRETTIER, 1, recorded!("prettier.txt")),
        (TSC, 2, recorded!("tsc.txt")),
        (RUFF_FORMAT, 1, recorded!("ruff-format.txt")),
    ] {
        for more in [
            "Fatal error: the compiler crashed\n",
            "[warn] Ignored unknown option\n",
        ] {
            for output in [format!("{output}{more}"), format!("{more}{output}")] {
                let said = repo.read(check, exit, &output).unwrap_err();
                assert!(said.contains("doesn't understand"), "{check}: {said}");
            }
        }
    }
    let said = repo
        .read(ESLINT, 1, "Browserslist: caniuse-lite is outdated\n")
        .unwrap_err();
    assert!(said.contains("doesn't understand"), "{said}");
    // tsc shortens long types, and then two findings can look the same.
    let cut = "src/two.ts(1,1): error TS2322: Type '{ a: 1; ... 5 more ...; g: 2; }' is not assignable to type 'X'.\n";
    assert!(repo.read(TSC, 2, cut).unwrap_err().contains("shortens"));
}

/// npm tells of its own updates, also when it only starts the tool for `npx`.
#[test]
fn what_npm_says_about_itself_under_npx_is_not_output_of_the_tool() {
    let repo = Repo::new();
    let notice =
        "npm notice\nnpm notice New minor version of npm available! 10.1.0 -> 10.9.0\nnpm notice\n";
    let output = format!("{}{notice}", recorded!("tsc.txt"));
    let found = repo.read(TSC, 2, &output).unwrap();
    assert_eq!(found, repo.read(TSC, 2, recorded!("tsc.txt")).unwrap());
}

#[test]
fn what_a_package_manager_prints_around_a_script_is_known() {
    let repo = Repo::new();
    repo.write("package.json", r#"{"scripts": {"types": "tsc --noEmit"}}"#);
    let gone = "src/two.ts(4,8): error TS2307";
    for (check, output) in [
        ("run: [npm, run, types]", recorded!("npm.txt")),
        ("run: [pnpm, run, types]", recorded!("pnpm.txt")),
        ("run: [yarn, run, types]", recorded!("yarn.txt")),
    ] {
        let output: String = output
            .lines()
            .filter(|l| !l.starts_with(gone))
            .map(|l| format!("{l}\n"))
            .collect();
        let found = repo
            .read(check, 2, &output)
            .unwrap_or_else(|e| panic!("{check}: {e}"));
        assert_eq!(found.len(), 3, "{check}");
        // Without the manager the same lines mean something else.
        assert!(repo.read(TSC, 2, &output).is_err(), "{check}");
    }
}

#[test]
fn only_one_plain_command_of_a_listed_tool_counts() {
    let repo = Repo::new();
    repo.write(
        "package.json",
        r#"{"scripts": {"lint": "eslint .", "both": "eslint . && tsc", "wide": "eslint . --max-warnings 0", "watched": "eslint .", "prewatched": "node gen.js"}}"#,
    );
    for yes in [
        ESLINT,
        PRETTIER,
        TSC,
        RUFF,
        RUFF_FORMAT,
        "run: [npm, run, lint]",
        "run: [npm, run, lint, --, --quiet]",
        "run: [node_modules/.bin/eslint, .]",
        "run: ['npm run lint'], shell: true",
        "run: [pnpm, exec, tsc, -p, web/tsconfig.json, --noEmit]",
        "run: [npx, eslint, ., --ext, '.ts,.tsx'], kind: lint",
    ] {
        assert!(matches!(repo.known(yes), Some(Ok(_))), "{yes}");
    }
    for no in [
        "run: [npm, run, both]",
        "run: [npm, run, lint, --silent]",
        "run: ['npm run lint && npm test'], shell: true",
        "run: ['eslint . | tee x'], shell: true",
        "run: [cargo, clippy]",
        "run: [golangci-lint, run]",
        "run: [mypy, .]",
        "run: [make, lint]",
        "run: [scripts/ruff, check]",
        // The tool alone isn't enough: a test or a build holds.
        "run: [npx, tsc, --noEmit], kind: build",
        "run: [npx, eslint, .], kind: test",
    ] {
        assert!(repo.known(no).is_none(), "{no}");
    }
    for (check, why) in [
        ("run: [npm, run, wide]", "warnings count"),
        ("run: [npx, eslint, ., --max-warnings=0]", "warnings count"),
        ("run: [npm, run, watched]", "prewatched"),
        ("run: [npx, eslint, ., --fix]", "changes files"),
        ("run: [npx, eslint, ., --cache]", "cache"),
        ("run: [npx, eslint, ., --cache-location, x]", "cache"),
        ("run: [npx, prettier, --check, ., --cache]", "cache"),
        ("run: [npx, prettier, .]", "no `--check`"),
        ("run: [npx, tsc, -b]", "first project"),
        (
            "run: [npx, tsc, --noEmit, --watch]",
            "doesn't know what `--watch`",
        ),
        ("run: [ruff, format, .]", "no `--check`"),
        // Any version, from anywhere.
        ("run: [eslint, .]", "packages of the repo"),
    ] {
        let said = repo.known(check).expect(check).err().expect(check);
        assert!(said.contains(why), "{check}: {said}");
    }
}

#[test]
fn a_rule_that_looks_at_other_files_proves_nothing() {
    let repo = Repo::new();
    let of = |rule: &str| {
        let file = r#"[{"filePath":"@ROOT@/src/one.js","messages":[{"ruleId":"RULE","severity":2,"message":"m","line":1}]}]"#;
        repo.read(ESLINT, 1, &file.replace("RULE", rule))
    };
    for rule in [
        "eqeqeq",
        "react-hooks/exhaustive-deps",
        "@typescript-eslint/no-explicit-any",
    ] {
        assert!(of(rule).is_ok(), "{rule}");
    }
    for rule in [
        "import/no-unresolved",
        "@typescript-eslint/no-unsafe-call",
        "my-plugin/x",
    ] {
        assert!(
            of(rule).unwrap_err().contains("not in the commit"),
            "{rule}"
        );
    }
}

#[test]
fn settings_that_can_differ_are_noticed() {
    let repo = Repo::new();
    let known = |check: &str| repo.known(check).unwrap().unwrap();
    let eslint = known("run: [npx, eslint, ., -c, conf/lint.js]");
    for file in [
        "eslint.config.js",
        "web/.eslintrc.json",
        "conf/lint.js",
        ".prettierrc",
    ] {
        assert!(eslint.is_settings(file), "{file}");
    }
    assert!(!eslint.is_settings("src/one.js"));
    assert!(known(TSC).is_settings("configs/strict.json"));
    assert!(known(RUFF).is_settings("ruff.toml"));

    let unclear = |file: &str, text: &str| {
        repo.write(file, text);
        known(ESLINT).unclear_settings(repo.root(), &[file.to_string()])
    };
    assert_eq!(
        unclear(
            "eslint.config.js",
            "import js from \"@eslint/js\";\nexport default [{files: [\"./src/**\"]}];\n"
        ),
        None
    );
    for own in [
        "import rules from './rules.js';",
        "const r = require(\"../rules\");",
    ] {
        assert!(
            unclear("eslint.config.js", own)
                .unwrap()
                .contains("other files"),
            "{own}"
        );
    }
    assert!(unclear(".eslintrc.json", "{\"extends\": [\"./base.json\"]}").is_some());
    assert!(
        unclear("eslint.config.ts", "export default [];")
            .unwrap()
            .contains("compiled")
    );
}

#[cfg(windows)]
fn link(target: &Path, link: &Path) {
    let native = |p: &Path| -> PathBuf { p.components().collect() };
    let out = preci_core::proc::command("cmd")
        .args(["/C", "mklink", "/J"])
        .args([native(link), native(target)])
        .output()
        .unwrap();
    assert!(out.status.success());
}

#[cfg(unix)]
fn link(target: &Path, link: &Path) {
    std::os::unix::fs::symlink(target, link).unwrap();
}

#[test]
fn a_package_that_is_a_folder_of_the_repo_is_found() {
    for at in [
        "node_modules/@me/lib",
        "node_modules/lib",
        "node_modules/.pnpm/a@1.0.0/node_modules/lib",
    ] {
        let repo = Repo::new();
        repo.write("packages/lib/index.ts", "");
        repo.write("node_modules/.store/real/index.js", "");
        repo.write("node_modules/plain/index.js", "");
        link(
            &repo.root().join("node_modules/.store/real"),
            &repo.root().join("node_modules/real"),
        );
        assert_eq!(package_in_repo(repo.root()), Ok(None));
        let from = repo.root().join(at);
        std::fs::create_dir_all(from.parent().unwrap()).unwrap();
        link(&repo.root().join("packages/lib"), &from);
        let found = package_in_repo(repo.root()).unwrap().expect(at);
        assert!(at.ends_with(&found), "{found}");
    }
}
