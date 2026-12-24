//! What was already broken on the base warns and doesn't hold a push. Everything else that fails
//! still does: something new, and whatever preci can't prove to be old.

use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};

use preci_testkit::{FixtureRepo, fixture, preci_command, sandboxed};
use serde_json::{Value, json};

const AGENT_ENV: [&str; 5] = [
    "CLAUDECODE",
    "CODEX_SANDBOX",
    "CURSOR_AGENT",
    "COPILOT_AGENT",
    "PRECI_HUMAN",
];
/// Prints the findings that a file of the repo holds, and fails when there are any. It counts its
/// runs outside the repo.
const TYPES: &str = "  types:\n    run: [\"echo run >> $COUNT; cat tsc.txt; test ! -s tsc.txt\"]\n    shell: true\n    kind: typecheck\n    parser: tsc\n";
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
}

impl World {
    /// `main` is pushed with these checks and files, and `feature` starts there.
    fn new(checks: &str, files: &[(&str, &str)]) -> World {
        let w = World {
            fx: fixture("empty"),
            outside: tempfile::tempdir().unwrap(),
        };
        w.fx.write(
            ".preci.yml",
            &format!("version: 1\nmode: block\nguard: warn\nchecks:\n{checks}"),
        );
        for (name, text) in files {
            w.fx.write(name, text);
        }
        w.commit("base");
        w.git(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
        w.git(&["checkout", "-q", "-b", "feature"]);
        w.change("work.txt", "work\n");
        w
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
            .current_dir(self.dir())
            .env("PRECI_CONFIG_DIR", self.outside.path())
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
        let mut child = self
            .preci(args)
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
        let payload = json!({
            "tool_name": "Bash", "tool_input": {"command": "git push"},
            "cwd": self.dir().to_string_lossy(),
        });
        let out = self.hook(&["hook", "claude", "pre-tool-use"], &payload.to_string());
        let said = text(&out);
        assert_eq!(out.status.code(), Some(expected), "{said}");
        assert!(!said.contains('✓'), "never green: {said}");
        assert!(!said.contains("internal error"), "{said}");
        said
    }

    fn report(&self) -> Value {
        serde_json::from_slice(&self.run(&["digest", "--json"]).stdout).unwrap()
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
    let w = World::new(TYPES, &[("tsc.txt", OLD)]);
    w.change("tsc.txt", &OLD.replace("(3,5)", "(40,9)"));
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
    let head = sandboxed("git")
        .arg("-C")
        .arg(w.dir())
        .args(["rev-parse", "HEAD"])
        .output();
    let head = String::from_utf8(head.unwrap().stdout).unwrap();
    let line = format!(
        "refs/heads/feature {} refs/heads/feature {}\n",
        head.trim(),
        "0".repeat(40)
    );
    let out = w.hook(&["hook", "git", "pre-push", "origin", "url"], &line);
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
    ];
    let w = World::new(TYPES, &[("tsc.txt", OLD)]);
    for new in new {
        w.change("tsc.txt", &format!("{OLD}{new}"));
        let said = w.push(HELD);
        assert!(said.contains("NEW"), "{new}: {said}");
        assert!(!said.contains("not by this change"), "{new}: {said}");
    }
    // Without it, the old one is only old again.
    w.change("tsc.txt", OLD);
    w.push(GOES);
    // Numbers in a message mean something: this is another failure of the same line.
    let w = World::new(
        TYPES,
        &[(
            "tsc.txt",
            "a.ts(1,1): error TS2554: Expected 2 arguments, but got 1.\n",
        )],
    );
    w.change(
        "tsc.txt",
        "a.ts(1,1): error TS2554: Expected 3 arguments, but got 1.\n",
    );
    let said = w.push(HELD);
    assert!(!said.contains("BASE-FAILING"), "{said}");
}

#[test]
fn an_error_that_the_parser_does_not_know_holds_the_push() {
    let w = World::new(TYPES, &[("tsc.txt", OLD)]);
    w.change(
        "tsc.txt",
        &format!("{OLD}\nFatal error: the compiler crashed\n"),
    );
    let said = w.push(HELD);
    assert!(said.contains("can't tell"), "{said}");
    assert!(said.contains("the compiler crashed"), "{said}");
}

#[test]
fn a_new_failure_in_another_check_holds_the_push() {
    let other = TYPES
        .replace("types:", "other:")
        .replace("tsc.txt", "other.txt");
    let w = World::new(
        &format!("{TYPES}{other}"),
        &[("tsc.txt", OLD), ("other.txt", "")],
    );
    w.change("other.txt", OLD);
    w.push(HELD);
}

#[test]
fn output_that_nobody_can_compare_holds_the_push() {
    let w = World::new(
        "  ci:\n    run: [\"echo 'error: boom'; exit 1\"]\n    shell: true\n",
        &[],
    );
    let said = w.push(HELD);
    assert!(
        said.contains("can't tell") && said.contains("compare"),
        "{said}"
    );
}

#[test]
fn a_base_that_does_not_finish_proves_nothing() {
    let slow = "  types:\n    run: [\"cat tsc.txt; test -f work.txt || sleep 120; exit 1\"]\n    shell: true\n    parser: tsc\n    timeout: 25s\n";
    let w = World::new(slow, &[("tsc.txt", OLD)]);
    let said = w.push(HELD);
    assert!(
        said.contains("can't tell") && said.contains("in time"),
        "{said}"
    );
}

/// Both sides use the packages of this folder, so a package that the change removed is missing on
/// both.
#[test]
fn a_change_of_the_packages_proves_nothing() {
    let w = World::new(TYPES, &[("tsc.txt", OLD), ("package.json", "{}")]);
    w.change("package.json", "{\"name\": \"x\"}");
    let said = w.push(HELD);
    assert!(
        said.contains("can't tell") && said.contains("package.json"),
        "{said}"
    );
}

/// On the base nothing made what it needs.
#[test]
fn a_check_that_needs_another_one_proves_nothing() {
    let first = "  gen:\n    run: [\"true\"]\n    shell: true\n";
    let w = World::new(
        &format!("{first}{TYPES}    depends_on: [gen]\n"),
        &[("tsc.txt", OLD)],
    );
    let said = w.push(HELD);
    assert!(
        said.contains("can't tell") && said.contains("gen"),
        "{said}"
    );
}

/// A build stops at its first errors, and what needs it doesn't run at all.
#[test]
fn the_warning_names_what_could_not_be_checked() {
    let build = "  build:\n    run: [\"cat build.txt; test ! -s build.txt\"]\n    shell: true\n    kind: build\n";
    let after = "  smoke:\n    run: [\"true\"]\n    shell: true\n    depends_on: [build]\n";
    let error = "error[E0425]: cannot find value `x` in this scope\n --> src/lib.rs:4:5\n  |\n4 |     x\n  |     ^ not found in this scope\n\nerror: could not compile `app` (lib) due to 1 previous error\n";
    let w = World::new(&format!("{build}{after}"), &[("build.txt", error)]);
    let said = w.push(GOES);
    assert!(said.contains("already broken on origin/main"), "{said}");
    assert!(
        said.contains("not checked") && said.contains("smoke"),
        "{said}"
    );
    w.change("build.txt", &error.replace("`x`", "`y`"));
    w.push(HELD);
}

#[test]
fn a_test_that_already_failed_warns_and_another_one_holds() {
    let checks = "  unit:\n    run: [\"mkdir -p .preci/out; cp junit.xml .preci/out/j.xml; exit 1\"]\n    shell: true\n    kind: test\n    report: { format: junit, path: .preci/out/j.xml }\n";
    let case = |name: &str| {
        format!(
            "<testcase classname=\"billing\" name=\"{name}\"><failure message=\"expected 1 to be 2\">t</failure></testcase>"
        )
    };
    let suite = |cases: &str| {
        format!("<testsuites><testsuite name=\"s\">{cases}</testsuite></testsuites>\n")
    };
    let w = World::new(checks, &[("junit.xml", &suite(&case("rounds")))]);
    let said = w.push(GOES);
    assert!(said.contains("already broken on origin/main"), "{said}");
    w.change("junit.xml", &suite(&(case("rounds") + &case("adds"))));
    let said = w.push(HELD);
    assert!(said.contains("NEW") && said.contains("adds"), "{said}");
}

#[test]
fn a_passing_push_never_asks_the_base() {
    let w = World::new(TYPES, &[("tsc.txt", "")]);
    let out = w.run(&["run", "--agent"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    assert_eq!(w.runs(), 1);
}

/// A failure that is known to be new settles it.
#[test]
fn the_base_is_not_asked_when_it_would_change_nothing() {
    let w = World::new(TYPES, &[("tsc.txt", "")]);
    w.git(&["checkout", "-q", "main"]);
    assert_eq!(w.run(&["run"]).status.code(), Some(0));
    w.git(&["checkout", "-q", "feature"]);
    w.change("tsc.txt", OLD);
    assert_eq!(w.runs(), 1);
    w.push(HELD);
    assert_eq!(w.runs(), 2);
}
