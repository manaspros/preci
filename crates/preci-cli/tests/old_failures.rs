//! Lint, formatting and type errors that were already there on the base warn and don't hold a push.
//! Everything else that fails still does: something new, a test or a build, and whatever preci can't
//! prove to be old.

use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};

use preci_testkit::{FixtureRepo, fixture, preci_command, sandboxed, write_program};
use serde_json::{Value, json};

const AGENT_ENV: [&str; 5] = [
    "CLAUDECODE",
    "CODEX_SANDBOX",
    "CURSOR_AGENT",
    "COPILOT_AGENT",
    "PRECI_HUMAN",
];
const TYPES: &str =
    "  types: { run: [node_modules/.bin/tsc, --noEmit], kind: typecheck, parser: tsc }\n";
/// Stands for TypeScript: it prints what `<project>.txt` holds. `COUNT` counts its runs.
const TSC: &str = r#"
const fs = require("fs"), path = require("path"), args = process.argv.slice(2);
const at = args.indexOf("-p"), project = at < 0 ? "tsconfig.json" : args[at + 1];
const list = (file) => fs.existsSync(file) ? fs.readFileSync(file, "utf8").split("\n").filter(Boolean) : [];
if (args.includes("--showConfig")) {
  console.log(fs.readFileSync(project, "utf8"));
} else if (args.includes("--listFilesOnly")) {
  for (const file of ["work.txt", ...list("reads.txt")]) console.log(path.resolve(file));
} else {
  fs.appendFileSync(process.env.COUNT, "run\n");
  const onBase = path.basename(process.cwd()).startsWith("base-");
  if (onBase && fs.existsSync("slow")) Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, 120000);
  if (onBase && fs.existsSync("writes")) fs.writeFileSync("writes", "changed");
  const found = fs.readFileSync(project.replace(".json", ".txt"), "utf8");
  process.stdout.write(found);
  process.exitCode = found ? 2 : 0;
}
"#;
/// Stands for ESLint. `<what it looks at>.lint` has a line `file|line|rule|message` for each finding.
/// `COUNT.reports` lists the files that it wrote its report to.
const ESLINT: &str = r#"
const fs = require("fs"), path = require("path"), args = process.argv.slice(2);
const what = args.find((a) => !a.startsWith("-")).replace(/^\.$/, "all");
const out = args.find((a) => a.startsWith("--output-file=")).slice("--output-file=".length);
const lines = fs.readFileSync(what + ".lint", "utf8").split("\n").filter(Boolean);
const report = lines.map((l) => l.split("|")).map(([file, line, ruleId, message, column]) => ({
  // As node answers on macOS: with the links of the folder it was started in followed.
  filePath: path.resolve(fs.realpathSync(process.cwd()), file),
  messages: [{ ruleId, severity: 2, message, ...(line && { line: Number(line), ...(column !== "-" && { column: Number(column || 1) }) }) }],
}));
fs.appendFileSync(process.env.COUNT + ".reports", path.resolve(out) + "\n");
fs.writeFileSync(out, JSON.stringify(report));
process.exitCode = lines.length ? 1 : 0;
"#;
/// Stands for Prettier: `format.txt` names the files that are not formatted.
const PRETTIER: &str = r#"
const files = require("fs").readFileSync("format.txt", "utf8").split("\n").filter(Boolean);
console.log("Checking formatting...");
for (const file of files) console.log("[warn] " + file);
if (files.length) console.log("[warn] Code style issues found in the above file. Run Prettier with --write to fix.");
process.exitCode = files.length ? 1 : 0;
"#;
const LINT: &str = "  all: { run: [node_modules/.bin/eslint, .], kind: lint }\n";
const CONFIG: &str = "{\"compilerOptions\": {\"noEmit\": true}}";
const OLD: &str =
    "src/a.ts(3,5): error TS2322: Type 'string' is not assignable to type 'number'.\n";
const GOES: i32 = 0;
const HELD: i32 = 2;

fn text(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

struct World {
    fx: FixtureRepo,
    outside: tempfile::TempDir,
    /// Where preci is started and where it keeps its state, when that is not by way of `dir` and
    /// `outside`.
    by: Option<(std::path::PathBuf, std::path::PathBuf)>,
}

impl World {
    /// `main` is pushed with these checks and files, and `feature` starts there.
    fn new(checks: &str, files: &[(&str, &str)]) -> World {
        let w = World {
            fx: fixture("empty"),
            outside: tempfile::tempdir().unwrap(),
            by: None,
        };
        w.fx.write(
            ".preci.yml",
            &format!("version: 1\nmode: block\nguard: warn\nchecks:\n{checks}"),
        );
        w.fx.write(".gitignore", "node_modules/\ngen/\n");
        for config in ["tsconfig.json", "other.json"] {
            w.fx.write(config, CONFIG);
        }
        // The file of [`OLD`]: a finding counts for the base only in a file that is there.
        w.fx.write("src/a.ts", "const a = 1;\n");
        for (name, text) in files {
            w.fx.write(name, text);
        }
        w.commit("base");
        w.install();
        w.git(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
        w.git(&["checkout", "-q", "-b", "feature"]);
        w.change("work.txt", "work\n");
        w
    }

    fn install(&self) {
        self.fx.write("node_modules/.package-lock.json", "{}");
        for (package, name, program) in [
            ("typescript", "tsc", TSC),
            ("eslint", "eslint", ESLINT),
            ("prettier", "prettier", PRETTIER),
        ] {
            let folder = format!("node_modules/{package}");
            let version = "{\"version\": \"5.9.3\"}";
            self.fx.write(&format!("{folder}/package.json"), version);
            self.fx.write(&format!("{folder}/bin/{name}"), program);
            let shim = format!(
                "#!/bin/sh\nexec node \"$(dirname \"$0\")/../{package}/bin/{name}\" \"$@\"\n"
            );
            write_program(self.dir().join(format!("node_modules/.bin/{name}")), shim);
        }
    }

    fn dir(&self) -> &Path {
        self.fx.dir.path()
    }

    fn git(&self, args: &[&str]) {
        let out = sandboxed("git")
            .arg("-C")
            .arg(self.dir())
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {}", text(&out));
    }

    fn commit(&self, message: &str) {
        self.git(&["add", "-A"]);
        self.git(&["commit", "-q", "-m", message]);
    }

    fn change(&self, name: &str, text: &str) {
        self.fx.write(name, text);
        self.commit("change");
    }

    fn preci(&self, args: &[&str]) -> Command {
        let mut cmd = preci_command();
        cmd.args(args)
            .current_dir(self.by.as_ref().map_or(self.dir(), |by| &by.0))
            .env(
                "PRECI_CONFIG_DIR",
                self.by.as_ref().map_or(self.outside.path(), |by| &by.1),
            )
            .env(
                "COUNT",
                self.outside
                    .path()
                    .join("count")
                    .to_string_lossy()
                    .replace('\\', "/"),
            );
        for name in AGENT_ENV {
            cmd.env_remove(name);
        }
        cmd
    }

    fn run(&self, args: &[&str]) -> Output {
        self.preci(args).output().unwrap()
    }

    fn hook(&self, args: &[&str], stdin: &str) -> Output {
        self.hook_with(args, stdin, &[])
    }

    fn hook_with(&self, args: &[&str], stdin: &str, envs: &[(&str, &str)]) -> Output {
        let mut child = self
            .preci(args)
            .envs(envs.iter().copied())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut pipe = child.stdin.take().unwrap();
        let _ = pipe.write_all(stdin.as_bytes());
        drop(pipe);
        child.wait_with_output().unwrap()
    }

    /// What an agent's `git push` comes to.
    #[track_caller]
    fn push(&self, expected: i32) -> String {
        self.push_with(expected, &[])
    }

    #[track_caller]
    fn push_with(&self, expected: i32, envs: &[(&str, &str)]) -> String {
        let payload = json!({
            "tool_name": "Bash", "tool_input": {"command": "git push"},
            "cwd": self.by.as_ref().map_or(self.dir(), |by| &by.0).to_string_lossy(),
        });
        let args = ["hook", "claude", "pre-tool-use"];
        let out = self.hook_with(&args, &payload.to_string(), envs);
        let said = text(&out);
        assert_eq!(out.status.code(), Some(expected), "{said}");
        assert!(!said.contains('✓'), "never green: {said}");
        assert!(!said.contains("internal error"), "{said}");
        // Nobody has to guess it from the labels.
        // The answer is JSON, or plain text when the push is held.
        let plain = said.replace("\\n", "\n");
        let line = |text: &str| plain.lines().any(|l| l.trim() == text);
        if said.contains("BASE-FAILING") || said.contains("can't tell") {
            assert_eq!(line("The push goes ahead."), expected == GOES, "{said}");
            assert_eq!(line("The push is held."), expected == HELD, "{said}");
        }
        said
    }

    fn report(&self) -> Value {
        serde_json::from_slice(&self.run(&["digest", "--json"]).stdout).unwrap()
    }

    /// What git's own hook answers.
    fn git_push(&self) -> Output {
        let head = sandboxed("git")
            .arg("-C")
            .arg(self.dir())
            .args(["rev-parse", "HEAD"])
            .output();
        let head = String::from_utf8(head.unwrap().stdout).unwrap();
        let line = format!(
            "refs/heads/feature {} refs/heads/feature {}\n",
            head.trim(),
            "0".repeat(40)
        );
        self.hook(&["hook", "git", "pre-push", "origin", "url"], &line)
    }

    /// How often the check ran, on both sides.
    fn runs(&self) -> usize {
        let count = std::fs::read_to_string(self.outside.path().join("count"));
        count.unwrap_or_default().lines().count()
    }
}

#[test]
fn what_the_base_has_too_warns_and_never_counts_as_passed() {
    // The line moved, and that makes it no other finding.
    let code = "1\n2\nold\n";
    let w = World::new(TYPES, &[("tsconfig.txt", OLD), ("src/a.ts", code)]);
    w.fx.write("src/a.ts", &format!("{}{code}", "new\n".repeat(37)));
    w.change("tsconfig.txt", &OLD.replace("(3,5)", "(40,5)"));
    let said = w.push(GOES);
    assert!(said.contains("already broken on origin/main"), "{said}");
    assert!(said.contains("not by this change"), "{said}");
    assert!(said.contains("BASE-FAILING"), "{said}");
    assert!(said.contains("preci explain types"), "{said}");

    let report = w.report();
    assert_eq!(report["checks"][0]["status"], "failed", "{report}");
    let failure = &report["checks"][0]["failures"][0];
    assert_eq!(failure["novelty"], "base_failing", "{report}");

    // The base is asked once, and a failure is never saved as a pass.
    assert_eq!(w.runs(), 2);
    for _ in 0..2 {
        let out = w.run(&["run", "--agent"]);
        assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    }
    assert_eq!(w.runs(), 4);

    // The other ways to a push say the same.
    let out = w.git_push();
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    assert!(
        text(&out).contains("already broken on origin/main"),
        "{}",
        text(&out)
    );
    // Nor does the agent get asked for a run that can't change it.
    let out = w.hook(&["hook", "claude", "stop"], "{}");
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
}

#[test]
fn one_new_finding_holds_the_push() {
    let new = [
        // Another file, another rule, another message, and one more of the same kind.
        OLD.replace("src/a.ts", "src/b.ts"),
        OLD.replace("TS2322", "TS2345"),
        OLD.replace("'number'", "'boolean'"),
        OLD.replace("(3,5)", "(9,5)"),
        // Only the second line says what is wrong.
        format!(
            "{}  Property 'x' is missing.\n",
            OLD.replace("(3,5)", "(9,5)")
        ),
    ];
    let w = World::new(TYPES, &[("tsconfig.txt", OLD)]);
    for new in new {
        w.change("tsconfig.txt", &format!("{OLD}{new}"));
        let said = w.push(HELD);
        assert!(said.contains("NEW"), "{new}: {said}");
        assert!(!said.contains("not by this change"), "{new}: {said}");
    }
    // Without it, the old one is only old again.
    w.change("tsconfig.txt", OLD);
    w.push(GOES);
}

/// Only the place of the finding itself may differ. Numbers in its text mean something.
#[test]
fn the_text_of_a_finding_is_compared_to_the_letter() {
    for (old, new) in [
        (
            "Expected 2 arguments, but got 1.",
            "Expected 3 arguments, but got 1.",
        ),
        ("Type '(1,2)' is wrong.", "Type '(1,3)' is wrong."),
        (
            "No overload on line 3 matches.",
            "No overload on line 4 matches.",
        ),
        (
            "Type '\"db:5432\"' is wrong.",
            "Type '\"db:5433\"' is wrong.",
        ),
        ("Type '\"a.ts:1\"' is wrong.", "Type '\"a.ts:2\"' is wrong."),
        ("Type '0x10' is wrong.", "Type '0x11' is wrong."),
    ] {
        let line = |text: &str| format!("a.ts(1,1): error TS2554: {text}\n");
        let w = World::new(TYPES, &[("tsconfig.txt", &line(old))]);
        w.change("tsconfig.txt", &line(new));
        let said = w.push(HELD);
        assert!(!said.contains("BASE-FAILING"), "{new}: {said}");
    }
}

/// `World` with an old failure where one thing makes the proof impossible.
#[track_caller]
fn proves_nothing(w: &World, why: &str) {
    let said = w.push(HELD);
    assert!(said.contains("can't tell") && said.contains(why), "{said}");
}

#[test]
fn whatever_can_hide_a_finding_holds_the_push() {
    let w = World::new(TYPES, &[("tsconfig.txt", OLD)]);
    w.change(
        "tsconfig.txt",
        &format!("{OLD}Fatal error: the compiler crashed\n"),
    );
    proves_nothing(&w, "the compiler crashed");
    // A syntax error: tsc looks at no types then.
    w.change(
        "tsconfig.txt",
        "src/a.ts(3,5): error TS1109: Expression expected.\n",
    );
    proves_nothing(&w, "stopped early");

    let config = CONFIG.replace("true", "true, \"declaration\": true");
    let w = World::new(TYPES, &[("tsconfig.txt", OLD), ("tsconfig.json", &config)]);
    proves_nothing(&w, "declarations");
    let config = CONFIG.replace("true", "true, \"tsBuildInfoFile\": \"./node_modules/x\"");
    let w = World::new(TYPES, &[("tsconfig.txt", OLD), ("tsconfig.json", &config)]);
    proves_nothing(&w, "tsBuildInfoFile");
}

#[test]
fn whatever_differs_on_the_base_holds_the_push() {
    // Both sides use the packages of this folder, so one that the change removed is missing on both.
    let w = World::new(TYPES, &[("tsconfig.txt", OLD), ("package.json", "{}")]);
    w.change("package.json", "{\"name\": \"x\"}");
    proves_nothing(&w, "package.json");
    let w = World::new(TYPES, &[("tsconfig.txt", OLD)]);
    w.change(
        "tsconfig.json",
        &CONFIG.replace("true", "true, \"strict\": true"),
    );
    proves_nothing(&w, "tsconfig.json changed");

    // Generated, and nothing makes it on the base.
    let w = World::new(
        TYPES,
        &[("tsconfig.txt", OLD), ("reads.txt", "gen/types.ts\n")],
    );
    w.fx.write("gen/types.ts", "");
    proves_nothing(&w, "gen/types.ts");

    let first = "  gen:\n    run: [\"true\"]\n    shell: true\n";
    let after = TYPES.replace(" }", ", depends_on: [gen] }");
    let w = World::new(&format!("{first}{after}"), &[("tsconfig.txt", OLD)]);
    proves_nothing(&w, "`gen`");
}

/// A link to the folder `target`: a junction on Windows, which needs no rights.
fn link(link: &Path, target: &Path) {
    std::fs::create_dir_all(link.parent().unwrap()).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(target, link).unwrap();
    #[cfg(windows)]
    {
        let native = |p: &Path| -> std::path::PathBuf { p.components().collect() };
        let out = Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .args([native(link), native(target)])
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", preci_testkit::told(&out));
    }
}

/// The base would read the package as this change has it.
#[test]
fn a_package_of_the_repo_itself_proves_nothing() {
    let w = World::new(
        TYPES,
        &[("tsconfig.txt", OLD), ("packages/lib/index.ts", "")],
    );
    link(
        &w.dir().join("node_modules/@me/lib"),
        &w.dir().join("packages/lib"),
    );
    proves_nothing(&w, "@me/lib");
}

#[test]
fn a_base_that_does_not_finish_proves_nothing() {
    let checks = TYPES.replace(" }", ", timeout: 25s }");
    let w = World::new(&checks, &[("tsconfig.txt", OLD), ("slow", "")]);
    proves_nothing(&w, "in time");
}

/// A reason not to know can be gone the next time.
#[test]
fn only_a_proven_failure_of_the_base_is_saved() {
    let missing = "src/b.ts(1,8): error TS2307: Cannot find module 'left-pad'.\n";
    let w = World::new(TYPES, &[("tsconfig.txt", &format!("{OLD}{missing}"))]);
    w.change("tsconfig.txt", OLD);
    for runs in [2, 4] {
        proves_nothing(&w, "on the base, it can't find a module");
        assert_eq!(w.runs(), runs);
    }
}

/// The second one would look at what the first one wrote.
#[test]
fn a_base_that_a_check_changed_proves_nothing() {
    let other = TYPES
        .replace("types:", "other:")
        .replace("--noEmit", "--noEmit, -p, other.json");
    let w = World::new(
        &format!("{TYPES}{other}"),
        &[("tsconfig.txt", OLD), ("other.txt", OLD), ("writes", "")],
    );
    proves_nothing(&w, "changed by another check");
}

#[test]
fn a_new_failure_in_another_check_holds_the_push() {
    let other = TYPES
        .replace("types:", "other:")
        .replace("--noEmit", "--noEmit, -p, other.json");
    let w = World::new(
        &format!("{TYPES}{other}"),
        &[("tsconfig.txt", OLD), ("other.txt", "")],
    );
    w.push(GOES);
    w.change("other.txt", OLD);
    w.push(HELD);
}

/// Any other command, and a test or a build with any tool. They say too little about what they
/// didn't get to.
#[test]
fn what_is_no_known_tool_holds_the_push_as_before() {
    let same = "cat tsconfig.txt; test ! -s tsconfig.txt";
    for kind in ["test", "build", "other"] {
        let checks =
            format!("  c: {{ run: [\"{same}\"], shell: true, kind: {kind}, parser: tsc }}\n");
        let w = World::new(&checks, &[("tsconfig.txt", OLD)]);
        let said = w.push(HELD);
        assert!(!said.contains("already broken"), "{kind}: {said}");
    }
    let checks = format!("  c: {{ run: [\"{same}\"], shell: true, kind: lint, parser: tsc }}\n");
    let w = World::new(&checks, &[("tsconfig.txt", OLD)]);
    proves_nothing(&w, "eslint, prettier, tsc and ruff");
    let w = World::new(
        &TYPES.replace("typecheck", "build"),
        &[("tsconfig.txt", OLD)],
    );
    w.push(HELD);
}

/// The steps of a workflow need each other only because one comes after the other.
#[test]
fn an_old_lint_error_does_not_switch_off_what_comes_after_it() {
    let after = "  unit: { run: [\"echo ran >> $COUNT.unit; cat unit.txt; test ! -s unit.txt\"], shell: true, kind: test, depends_on: [types] }\n";
    let w = World::new(
        &format!("{TYPES}{after}"),
        &[("tsconfig.txt", OLD), ("unit.txt", "")],
    );
    w.push(GOES);
    let ran = w.outside.path().join("count.unit");
    assert_eq!(std::fs::read_to_string(&ran).unwrap().lines().count(), 1);
    w.change("unit.txt", "FAILED\n");
    w.push(HELD);

    // What needs a build that failed has nothing to run with.
    let build = "  build: { run: [\"exit 1\"], shell: true, kind: build }\n";
    let w = World::new(
        &format!("{build}{}", after.replace("types", "build")),
        &[("unit.txt", "")],
    );
    w.push(HELD);
    assert!(!w.outside.path().join("count.unit").exists());
}

#[test]
fn a_passing_push_never_asks_the_base() {
    let w = World::new(TYPES, &[("tsconfig.txt", "")]);
    let out = w.run(&["run", "--agent"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    assert_eq!(w.runs(), 1);
}

/// A failure that is known to be new settles it.
#[test]
fn the_base_is_not_asked_when_it_would_change_nothing() {
    let w = World::new(TYPES, &[("tsconfig.txt", "")]);
    w.git(&["checkout", "-q", "main"]);
    assert_eq!(w.run(&["run"]).status.code(), Some(0));
    w.git(&["checkout", "-q", "feature"]);
    w.change("tsconfig.txt", OLD);
    assert_eq!(w.runs(), 1);
    w.push(HELD);
    assert_eq!(w.runs(), 2);
}

/// Both write a report, and the one that runs last must not speak for the other.
#[test]
fn two_checks_with_the_same_tool_keep_their_own_findings() {
    let old = "src/old.js|1|no-undef|'x' is not defined.\n";
    let new = "tests/t.js|1|no-undef|'y' is not defined.\n";
    let src = "  src: { run: [node_modules/.bin/eslint, src], kind: lint, depends_on: [all] }\n";
    let files = [("all.lint", old), ("src.lint", old), ("src/old.js", "x\n")];
    let w = World::new(&format!("{LINT}{src}"), &files);
    w.push(GOES);
    w.fx.write("tests/t.js", "y\n");
    w.change("all.lint", &format!("{old}{new}"));
    let said = w.push(HELD);
    assert!(said.contains("tests/t.js"), "{said}");
    let report = w.report();
    let found = |at: usize| {
        let failures = report["checks"][at]["failures"].as_array().unwrap();
        let files = failures.iter().map(|f| f["file"].as_str().unwrap());
        files.map(String::from).collect::<Vec<_>>()
    };
    assert_eq!(found(0), ["src/old.js", "tests/t.js"], "{report}");
    assert_eq!(found(1), ["src/old.js"], "{report}");

    // Here and on the base, each run has a file of its own, and none of them stays.
    let reports = w.outside.path().join("count.reports");
    let reports = std::fs::read_to_string(reports).unwrap();
    let all: Vec<&str> = reports.lines().collect();
    let different: std::collections::BTreeSet<&&str> = all.iter().collect();
    assert_eq!(all.len(), different.len(), "{reports}");
    assert!(
        all.iter().all(|file| !Path::new(file).exists()),
        "{reports}"
    );
}

/// Nobody can say whose report it is, so neither the digest nor the push may go by it.
#[test]
fn a_report_that_two_checks_share_belongs_to_neither() {
    let check = |name: &str, what: &str, more: &str| {
        format!(
            "  {name}: {{ run: [node_modules/.bin/eslint, {what}, --output-file=gen/out.json], kind: lint, report: {{ format: eslint-json, path: gen/out.json }}{more} }}\n"
        )
    };
    let files = [
        ("all.lint", "a.js|1|no-undef|'x' is not defined.\n"),
        ("src.lint", "b.js|1|no-undef|'y' is not defined.\n"),
    ];
    let both = format!("{}{}", check("all", ".", ""), check("src", "src", ""));
    let w = World::new(&both, &files);
    let said = w.push(HELD);
    let why = "`all` and `src` write the same report";
    assert!(said.contains(why) && said.contains("can't tell"), "{said}");
    assert!(!said.contains("a.js") && !said.contains("b.js"), "{said}");

    // One after the other, each report is read before the next check starts.
    let after = check("src", "src", ", depends_on: [all]");
    let w = World::new(&format!("{}{after}", check("all", ".", "")), &files);
    let said = w.push(HELD);
    assert!(said.contains("a.js") && said.contains("b.js"), "{said}");
}

/// What is not in the push may be what the checks saw.
#[test]
fn an_old_failure_does_not_hide_that_something_is_not_in_the_push() {
    let w = World::new(TYPES, &[("tsconfig.txt", OLD), ("notes.txt", "")]);
    w.fx.write("notes.txt", "not committed");
    let says = "1 changed file is not in this push";
    let said = w.push(GOES);
    assert!(said.contains(says), "{said}");
    assert!(said.contains("already broken"), "{said}");
    let out = w.git_push();
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    assert!(text(&out).contains(says), "{}", text(&out));
}

/// The commits of a local `main` go out with this push, so what they broke is not old.
#[test]
fn a_base_that_no_remote_has_proves_nothing() {
    let w = World::new(TYPES, &[("tsconfig.txt", OLD)]);
    w.git(&["update-ref", "-d", "refs/remotes/origin/main"]);
    proves_nothing(&w, "on no remote");
    let said = w.push(HELD);
    assert!(!said.contains("already broken"), "{said}");
}

/// One is repaired and another one with the same text appears, so the count is the same.
#[test]
fn a_new_finding_with_the_text_of_a_repaired_one_is_new() {
    let at = |line: u32| format!("src/a.js|{line}|no-empty|Empty block statement.\n");
    let code = "1\nbad\n3\n4\n5\n6\n";
    let files = [("all.lint", &*at(2)), ("src/a.js", code)];
    // On a line that the push changed, and on one that it didn't.
    for (now, line) in [("1\ngood\n3\n4\nbad\n6\n", 5), ("1\ngood\n3\n4\n5\n6\n", 6)] {
        let w = World::new(LINT, &files);
        w.fx.write("src/a.js", now);
        w.change("all.lint", &at(line));
        let said = w.push(HELD);
        assert!(said.contains("NEW"), "{said}");
    }
    // Lines before it came and went.
    let w = World::new(LINT, &files);
    w.fx.write("src/a.js", "0\n0\n0\n1\nbad\n3\nx\n5\n6\n");
    w.change("all.lint", &at(5));
    w.push(GOES);
}

#[test]
fn a_finding_without_a_line_says_nothing_in_a_file_that_the_push_touches() {
    let found = "src/a.js||no-empty|Empty file.\n";
    let w = World::new(LINT, &[("all.lint", found), ("src/a.js", "1\n")]);
    w.push(GOES);
    w.change("src/a.js", "2\n");
    proves_nothing(&w, "no line");
}

/// The owner of a repo decided that: old formatting doesn't hold a push.
#[test]
fn a_file_that_was_not_formatted_only_warns_when_the_push_touches_it() {
    let checks = "  format: { run: [node_modules/.bin/prettier, --check, .], kind: lint }\n";
    let files = [("format.txt", "a.js\n"), ("a.js", "1\n"), ("b.js", "1\n")];
    let w = World::new(checks, &files);
    w.change("a.js", "2\n");
    w.push(GOES);
    w.change("format.txt", "a.js\nb.js\n");
    w.push(HELD);
}

/// The base is asked while the slow check still runs, so there is time for it.
#[cfg(debug_assertions)]
#[test]
fn at_the_limit_an_old_failure_is_known_to_be_old() {
    let slow = "  slow: { run: [node, -e, \"setTimeout(() => {}, 600000)\"], kind: test }\n";
    let w = World::new(&format!("{TYPES}{slow}"), &[("tsconfig.txt", OLD)]);
    let said = w.push_with(GOES, &[("PRECI_TEST_PUSH_LIMIT", "120s")]);
    assert!(said.contains("already broken on origin/main"), "{said}");
    assert!(said.contains("Not finished: slow."), "{said}");
    assert!(!said.contains("Fix the other problems"), "{said}");
}

/// A file can still change while the checks run, so the answer of the base counts for nobody until
/// the run has looked at the end. A second push of the same commit that can't wait is held.
#[cfg(debug_assertions)]
#[test]
fn an_old_failure_is_not_called_old_before_the_run_is_over() {
    let slow = "  slow: { run: [node, -e, \"setTimeout(() => {}, 600000)\"], kind: test }\n";
    let w = World::new(&format!("{TYPES}{slow}"), &[("tsconfig.txt", OLD)]);
    let payload = json!({
        "tool_name": "Bash", "tool_input": {"command": "git push"},
        "cwd": w.dir().to_string_lossy(),
    });
    let mut first = w
        .preci(&["hook", "claude", "pre-tool-use"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut pipe = first.stdin.take().unwrap();
    pipe.write_all(payload.to_string().as_bytes()).unwrap();
    drop(pipe);
    // The answer of the base is saved as soon as there is one.
    let answers = w.dir().join(".git/preci/cache/base");
    let answered = || std::fs::read_dir(&answers).is_ok_and(|mut all| all.next().is_some());
    let start = std::time::Instant::now();
    while !answered() && start.elapsed().as_secs() < 180 {
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    let had_an_answer = answered();
    std::thread::sleep(std::time::Duration::from_secs(2));
    let runs = std::fs::read_dir(w.dir().join(".git/preci/runs")).unwrap();
    let noted: String = runs
        .flatten()
        .filter_map(|run| std::fs::read_to_string(run.path().join("finished.txt")).ok())
        .collect();
    let said = w.push_with(HELD, &[("PRECI_TEST_PUSH_LIMIT", "15s")]);
    first.kill().unwrap();
    first.wait().unwrap();
    assert!(had_an_answer, "the base was asked while the slow check ran");
    assert!(noted.contains("failed\ttypes"), "{noted}");
    assert!(!noted.contains("old\ttypes"), "{noted}");
    assert!(!said.contains("already broken"), "{said}");
}

/// Somebody can run `git add` at any time, and it fails while another git holds the lock.
#[test]
fn a_push_never_writes_the_index() {
    let w = World::new(TYPES, &[("tsconfig.txt", OLD), ("notes.txt", "same")]);
    // The same text at another time, so git reads the file again.
    let long_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
    let notes = std::fs::File::options()
        .write(true)
        .open(w.dir().join("notes.txt"));
    notes.unwrap().set_modified(long_ago).unwrap();
    let index = || std::fs::read(w.dir().join(".git/index")).unwrap();
    let before = index();
    let said = w.push(GOES);
    assert!(!said.contains("not in this push"), "{said}");
    assert!(w.git_push().status.success());
    assert!(before == index());
}

/// A finding of the ESLint stand-in.
fn found(file: &str, line: u32, rule: &str) -> String {
    format!("{file}|{line}|{rule}|the {rule} message.\n")
}

/// `before` is on the base with the findings `old`. The push makes `after` of it, and the tool finds
/// `now` then. Each diff algorithm that a person can set.
#[track_caller]
fn push_of(before: &str, old: &str, after: &str, now: &str, expected: i32) {
    for algorithm in ["myers", "minimal", "patience", "histogram"] {
        let w = World::new(LINT, &[("all.lint", old), ("src/a.py", before)]);
        w.git(&["config", "diff.algorithm", algorithm]);
        w.fx.write("src/a.py", after);
        w.change("all.lint", now);
        let said = w.push(expected);
        assert_eq!(
            said.contains("already broken"),
            expected == GOES,
            "{algorithm}: {said}"
        );
    }
}

/// The diff can give the new code the lines of the repaired one.
#[test]
fn a_repaired_finding_does_not_vouch_for_a_copy_of_its_code() {
    let f = "def f():\n    try:\n        print(1)\n    except:\n        pass\n";
    let repaired = f.replace("except:", "except ValueError:");
    let g = f.replace("f()", "g()").replace("print(1)", "print(2)");
    let old = found("src/a.py", 4, "E722");
    let behind = format!("{repaired}\n\n{g}");
    push_of(f, &old, &behind, &found("src/a.py", 11, "E722"), HELD);
    let before = format!("{g}\n\n{repaired}");
    push_of(f, &old, &before, &found("src/a.py", 4, "E722"), HELD);

    let users = "def load_users():\n    try:\n        return read(\"users\")\n    except OSError as e:\n        return []\n";
    let repaired = users.replace(" as e:", ":");
    let orders = users.replace("users", "orders");
    let old = found("src/a.py", 4, "F841");
    let behind = format!("{repaired}\n\n{orders}");
    push_of(users, &old, &behind, &found("src/a.py", 11, "F841"), HELD);
    let before = format!("{orders}\n\n{repaired}");
    push_of(users, &old, &before, &found("src/a.py", 4, "F841"), HELD);
}

const SERVICE: &str = r#"import json
import os
import logging

log = logging.getLogger(__name__)


def load(path):
    with open(path) as handle:
        return json.load(handle)


def save(path, data):
    try:
        with open(path, "w") as handle:
            json.dump(data, handle)
    except:
        log.warning("could not save %s", path)


def names(data):
    return sorted(data)
"#;

const ROUTES: &str = r#"const express = require("express");
const users = require("./users");

const router = express.Router();

router.get("/users", async (req, res) => {
  const all = await users.all();
  res.json(all);
});

router.post("/users", async (req, res) => {
  var created = await users.create(req.body);
  res.status(201).json(created);
});

router.delete("/users/:id", async (req, res) => {
  await users.remove(req.params.id);
  res.status(204).end();
});

module.exports = router;
"#;

const CART: &str = r#"export interface Item {
  id: string;
  price: number;
}

export class Cart {
  private items: Item[] = [];

  add(item: Item): void {
    this.items.push(item);
  }

  total(): number {
    let sum: any = 0;
    for (const item of this.items) {
      sum += item.price;
    }
    return sum;
  }

  clear(): void {
    this.items = [];
  }
}
"#;

/// Old lint in a file that somebody works on must not hold the push.
#[test]
fn an_old_finding_still_only_warns_when_the_code_around_it_changes() {
    // The unused import and the bare except.
    let old = found("src/a.py", 2, "F401") + &found("src/a.py", 17, "E722");
    // A line added above, and the function after the finding changed.
    let after = SERVICE
        .replace("import json\n", "import csv\nimport json\n")
        .replace("sorted(data)", "sorted(data, key=str.lower)");
    let now = found("src/a.py", 3, "F401") + &found("src/a.py", 18, "E722");
    push_of(SERVICE, &old, &after, &now, GOES);

    let old = found("src/a.py", 12, "no-var");
    // The route before it got two lines more, the one after it one.
    let after = ROUTES
        .replace(
            "  const all = await users.all();\n",
            "  const page = Number(req.query.page || 1);\n  const all = await users.all(page);\n  res.set(\"x-page\", page);\n",
        )
        .replace("  res.status(204).end();", "  log(req.params.id);\n  res.status(204).end();");
    push_of(ROUTES, &old, &after, &found("src/a.py", 14, "no-var"), GOES);

    let old = found("src/a.py", 14, "no-explicit-any");
    // An import above, and the functions before and after it changed.
    let after = format!("import {{ round }} from \"./money\";\n\n{CART}")
        .replace("this.items.push(item);", "this.items.push({ ...item });")
        .replace("this.items = [];\n  }\n}", "this.items.length = 0;\n  }\n}");
    push_of(
        CART,
        &old,
        &after,
        &found("src/a.py", 16, "no-explicit-any"),
        GOES,
    );
    // Lines taken away above.
    let after = CART.replace("  id: string;\n", "");
    push_of(
        CART,
        &old,
        &after,
        &found("src/a.py", 13, "no-explicit-any"),
        GOES,
    );
}

/// ESLint and Ruff end a line at a lone CR, U+2028 and U+2029, and git doesn't, so the numbers of
/// the two are not the same lines.
#[test]
fn other_line_ends_in_a_touched_file_prove_nothing() {
    for end in ["\r", "\u{2028}", "\u{2029}"] {
        let code = format!("a = 1{end}b = 2\nc = 3\nd = 4\n");
        let w = World::new(
            LINT,
            &[
                ("all.lint", &found("src/a.py", 3, "E1")),
                ("src/a.py", &code),
            ],
        );
        w.push(GOES);
        w.change("src/a.py", &format!("{code}e = 5\n"));
        proves_nothing(&w, "line ends");
    }
}

/// The added line end makes git call the last line changed.
#[test]
fn a_line_added_after_a_finding_on_the_last_line_keeps_it_old() {
    let code = "a = 1\nb = 2\nprint(c)";
    let old = found("src/a.py", 3, "F821");
    push_of(code, &old, &format!("{code}\nd = 4\n"), &old, GOES);
}

/// What the tool calls `SRC/a.py` or a link is not known to be what git calls so.
#[test]
fn a_finding_in_no_file_of_the_base_under_that_name_proves_nothing() {
    let old = found("SRC/a.py", 1, "E1");
    let w = World::new(LINT, &[("all.lint", &old), ("src/a.py", "a = 1\nb = 2\n")]);
    proves_nothing(&w, "SRC/a.py");

    // A link, whose target can change while git names only the target.
    let old = found("link.py", 1, "E1");
    let w = World::new(LINT, &[("all.lint", &old)]);
    w.git(&["checkout", "-q", "main"]);
    w.fx.write("target", "src/a.py");
    let id = sandboxed("git")
        .arg("-C")
        .arg(w.dir())
        .args(["hash-object", "-w", "target"])
        .output()
        .unwrap();
    let id = String::from_utf8(id.stdout).unwrap();
    let info = format!("120000,{},link.py", id.trim());
    std::fs::remove_file(w.dir().join("target")).unwrap();
    std::fs::write(w.dir().join("link.py"), "src/a.py").unwrap();
    w.git(&["config", "core.symlinks", "false"]);
    w.git(&["update-index", "--add", "--cacheinfo", &info]);
    w.git(&["commit", "-q", "-m", "link"]);
    w.git(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
    w.git(&["checkout", "-q", "-b", "other"]);
    w.change("work.txt", "work\n");
    proves_nothing(&w, "link.py");
}

#[test]
fn a_renamed_file_keeps_its_old_findings() {
    let code = "a = 1\nb = c\nd = 4\n";
    let old = found("src/a.py", 2, "F821");
    let w = World::new(LINT, &[("all.lint", &old), ("src/a.py", code)]);
    w.git(&["mv", "src/a.py", "src/b.py"]);
    w.change("all.lint", &found("src/b.py", 2, "F821"));
    w.push(GOES);
    // One more on another line is new there too.
    w.change(
        "all.lint",
        &(found("src/b.py", 2, "F821") + &found("src/b.py", 3, "F821")),
    );
    w.push(HELD);
}

/// The folders of a run are named after the check, and `:` can't be in a name on Windows.
#[test]
fn a_check_with_a_colon_in_its_name_can_be_old() {
    let checks = TYPES.replace("types:", "\"types:all\":");
    let w = World::new(&checks, &[("tsconfig.txt", OLD)]);
    w.push(GOES);
}

/// `prettier --check .` reads every file of the folder that nothing ignores, also a report that
/// another check is writing. It doesn't read `.git/info/exclude`.
#[test]
fn the_reports_that_preci_asks_for_are_not_in_the_folder() {
    let w = World::new(LINT, &[("all.lint", "")]);
    w.change("all.lint", &found("src/a.py", 1, "E1"));
    w.push(HELD);
    let reports = std::fs::read_to_string(w.outside.path().join("count.reports")).unwrap();
    let dir = w.dir().canonicalize().unwrap();
    for report in reports.lines() {
        let mut at = Path::new(report).parent().unwrap();
        // The report itself is gone by now, and so may be its folders.
        while !at.exists() {
            at = at.parent().unwrap();
        }
        let inside = at.canonicalize().unwrap();
        let inside = inside.strip_prefix(&dir);
        assert!(inside.map_or(true, |at| at.starts_with(".git")), "{report}");
    }
}

#[test]
fn a_notebook_finding_names_a_line_of_a_cell_and_not_of_the_file() {
    if !has_ruff() {
        return;
    }
    let cell = |code: &[&str]| {
        json!({"cell_type": "code", "execution_count": null, "metadata": {}, "outputs": [],
               "source": code.iter().map(|l| format!("{l}\n")).collect::<Vec<_>>()})
    };
    let notebook = |cells: &[Value]| {
        let all = json!({"cells": cells, "metadata": {}, "nbformat": 4, "nbformat_minor": 5});
        format!("{}\n", serde_json::to_string_pretty(&all).unwrap())
    };
    let bad = ["try:", "    print(1)", "", "except:", "    pass"];
    let good = ["try:", "    print(1)", "", "except ValueError:", "    pass"];
    let first = ["x = 1", "y = 2", "z = 3"];
    let checks = "  py: { run: [ruff, check, .], kind: lint }\n";
    let w = World::new(
        checks,
        &[("n.ipynb", &notebook(&[cell(&bad), cell(&first)]))],
    );
    w.push(GOES);
    let cells = [cell(&good), cell(&first), cell(&bad)];
    w.change("n.ipynb", &notebook(&cells));
    proves_nothing(&w, "names no line");
}

/// Such as `/var` on macOS: the tool answers with the real path, and preci may know the folder by
/// the way through the link.
#[test]
fn an_old_finding_is_old_when_folders_are_reached_through_a_link() {
    let old = found("src/a.py", 1, "E1");
    for (repo_by_link, state_by_link) in [(false, true), (true, false)] {
        let mut w = World::new(LINT, &[("all.lint", &old), ("src/a.py", "a = 1\nb = 2\n")]);
        let links = tempfile::tempdir().unwrap();
        let state = links.path().join("state");
        let repo = links.path().join("repo");
        link(&state, w.outside.path());
        link(&repo, w.dir());
        let repo = match repo_by_link {
            true => repo,
            false => w.dir().to_path_buf(),
        };
        let state = match state_by_link {
            true => state,
            false => w.outside.path().to_path_buf(),
        };
        w.by = Some((repo, state));
        let said = w.push(GOES);
        assert!(said.contains("already broken"), "{said}");
    }
}

/// A real tool that the machine that runs the tests may lack. GitHub's installs it, so there its
/// absence fails the test.
fn installed(name: &str, there: bool) -> bool {
    if !there {
        assert!(
            std::env::var_os("GITHUB_ACTIONS").is_none(),
            "{name} is not installed: the workflow has to install it"
        );
        eprintln!("skipped: {name} is not installed");
    }
    there
}

fn has_ruff() -> bool {
    let ruff = sandboxed("ruff").arg("--version").output();
    installed("ruff", ruff.is_ok_and(|out| out.status.success()))
}

/// The program of a globally installed TypeScript, found by way of `tsc` on the `PATH`.
fn real_tsc() -> Option<std::path::PathBuf> {
    let path = std::env::var_os("PATH")?;
    let found = std::env::split_paths(&path).find_map(|dir| {
        let beside = dir.join("node_modules/typescript/bin/tsc");
        let linked = dir.join("tsc").canonicalize().ok();
        let linked = linked.filter(|to| to.ends_with("typescript/bin/tsc"));
        Some(beside).filter(|p| p.is_file()).or(linked)
    });
    installed("typescript", found.is_some());
    found
}

/// One error repaired and another added on the same line, in a file that the push doesn't touch.
#[test]
fn another_column_of_the_same_line_is_new() {
    let Some(tsc) = real_tsc() else {
        return;
    };
    let tsc = tsc.to_string_lossy().replace('\\', "/");
    let vals = |width: &str, height: &str| {
        format!("export const width = {width};\nexport const height = {height};\n")
    };
    let user = "import { height, width } from \"./vals\";\ndeclare function area(n: number): number;\nexport const both = area(width) + area(height);\n";
    let w = World::new(
        TYPES,
        &[("src/vals.ts", &vals("\"a\"", "1")), ("src/use.ts", user)],
    );
    write_program(
        w.dir().join("node_modules/.bin/tsc"),
        format!("#!/bin/sh\nexec node \"{tsc}\" \"$@\"\n"),
    );
    w.push(GOES);
    w.change("src/vals.ts", &vals("1", "\"a\""));
    let said = w.push(HELD);
    assert!(said.contains("NEW"), "{said}");
}

/// The same for ESLint, and a tool that gives a column on one side only proves nothing.
#[test]
fn a_finding_is_old_only_in_the_same_column() {
    let at = |column: &str| format!("src/a.py|1|E1|Bad.|{column}\n");
    let files = [("all.lint", at("5")), ("src/a.py", "a = 1\nb = 2\n".into())];
    let files: Vec<(&str, &str)> = files.iter().map(|(n, t)| (*n, t.as_str())).collect();
    let w = World::new(LINT, &files);
    w.push(GOES);
    for (column, expected) in [("9", HELD), ("-", HELD), ("5", GOES)] {
        w.change("all.lint", &at(column));
        w.push(expected);
    }
}

/// The review's input: `f()` is repaired, and `g()` brings the same lines along with a new error.
#[test]
fn old_lines_reused_at_the_end_of_a_file_prove_nothing() {
    if !has_ruff() {
        return;
    }
    let old = "def f():\n    try:\n        print(1)\n    except:\n        pass\n";
    let new = "def f():\n    try:\n        print(3)\n    except ValueError:\n        pass\n\n\ndef g(db):\n    db.drop_all()\n    try:\n        print(1)\n    except:\n        pass\n";
    let checks = "  py: { run: [ruff, check, .], kind: lint }\n";
    let w = World::new(checks, &[("a.py", old)]);
    w.push(GOES);
    w.change("a.py", new);
    w.push(HELD);
}

/// A check that writes nothing there gets no folder in the repo for it.
#[test]
fn no_report_folder_is_made_when_nothing_goes_there() {
    let w = World::new(TYPES, &[("tsconfig.txt", OLD)]);
    w.push(GOES);
    assert!(!w.dir().join(".preci/out").exists());
}
