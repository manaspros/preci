//! What a second try and a run of the base prove. A test counts as passed there only when that run
//! names it as a test that ran and didn't fail. Otherwise the failure gets no label, and nothing goes
//! into the history.

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use preci_testkit::{FixtureRepo, fixture};
use serde_json::Value;

struct Env {
    fx: FixtureRepo,
    /// preci's own settings, and files the checks use that are not part of the repo.
    outside: tempfile::TempDir,
}

fn git(dir: &Path, args: &[&str]) {
    let out = preci_testkit::sandboxed("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
        .args(args)
        .output()
        .expect("run git");
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "git {args:?}: {said}");
}

fn slashed(p: &Path) -> String {
    p.to_string_lossy().replace('\\', "/")
}

/// A JUnit report of `(file, name, message of the failure)`.
fn junit(tests: &[(&str, &str, Option<&str>)]) -> String {
    let text = |s: &str| {
        s.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
    };
    let cases: String = tests
        .iter()
        .map(|(file, name, failed)| {
            let inner = failed.map_or(String::new(), |m| {
                format!("<failure message=\"{}\">trace</failure>", text(m))
            });
            let name = text(name);
            format!("<testcase classname=\"{file}\" name=\"{name}\">{inner}</testcase>")
        })
        .collect();
    format!("<testsuites><testsuite name=\"s\">{cases}</testsuite></testsuites>")
}

const CI: &str = "  unit:\n    run: [bin/ci]\n    kind: test\n    rerun_failed: 1\n    report: { format: junit, path: .preci/out/j.xml }\n";

/// Which try this is, in `$n`. The base has its own report too, but the same count.
fn count(env: &Env) -> String {
    let starts = slashed(&env.outside("starts"));
    format!("echo x >> '{starts}'\nn=$(($(wc -l < '{starts}')))\nmkdir -p .preci/out\n")
}

impl Env {
    fn new(checks: &str) -> Env {
        let env = Env {
            fx: fixture("empty"),
            outside: tempfile::tempdir().unwrap(),
        };
        let yml = format!("version: 1\nmode: block\nguard: warn\nchecks:\n{checks}");
        env.fx.write(".preci.yml", &yml);
        env
    }

    fn dir(&self) -> &Path {
        self.fx.dir.path()
    }

    fn outside(&self, name: &str) -> PathBuf {
        self.outside.path().join(name)
    }

    fn save(&self, name: &str, text: &str) -> String {
        std::fs::write(self.outside(name), text).unwrap();
        slashed(&self.outside(name))
    }

    fn script(&self, body: &str) {
        self.fx.write("bin/ci", &format!("#!/bin/sh\n{body}\n"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let path = self.dir().join("bin/ci");
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
    }

    /// Each try takes the next of `tries`: a report, if it writes one, and its exit code.
    fn tries(&self, tries: &[(Option<String>, i32)]) {
        let mut body = count(self);
        body.push_str("case $n in\n");
        for (i, (report, code)) in tries.iter().enumerate() {
            let copy = report.as_ref().map_or(String::new(), |xml| {
                let from = self.save(&format!("{i}.xml"), xml);
                format!("cp '{from}' .preci/out/j.xml;")
            });
            let which = match i + 1 == tries.len() {
                true => "*".to_string(),
                false => (i + 1).to_string(),
            };
            body.push_str(&format!("{which}) {copy} echo done; exit {code} ;;\n"));
        }
        body.push_str("esac");
        self.script(&body);
    }

    /// A stand-in for vitest on PATH.
    fn vitest(&self, body: &str) {
        let tools = self.outside("tools");
        std::fs::create_dir_all(&tools).unwrap();
        let script = tools.join("vitest");
        let args = slashed(&self.outside("args"));
        let text = format!(
            "#!/bin/sh\necho \"$*\" >> '{args}'\n{}{body}\n",
            count(self)
        );
        std::fs::write(&script, text).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        #[cfg(windows)]
        {
            let out = preci_testkit::sandboxed("git")
                .arg("--exec-path")
                .output()
                .unwrap();
            let git = String::from_utf8_lossy(&out.stdout).trim().to_string();
            let shim = format!("@\"{git}/../../../usr/bin/sh.exe\" \"%~dp0vitest\" %*\r\n");
            std::fs::write(tools.join("vitest.cmd"), shim).unwrap();
        }
    }

    fn commit(&self) {
        git(self.dir(), &["add", "-A"]);
        git(self.dir(), &["commit", "-q", "-m", "work"]);
    }

    /// What is committed now becomes the base, and there is a change after it.
    fn branch(&self) {
        self.commit();
        let base = ["update-ref", "refs/remotes/origin/main", "HEAD"];
        git(self.dir(), &base);
        git(self.dir(), &["checkout", "-q", "-b", "feature"]);
        self.fx.write("change.txt", "change\n");
        self.commit();
    }

    fn preci(&self, args: &[&str]) -> Output {
        let mut path = vec![self.outside("tools")];
        path.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap()));
        let mut cmd: Command = preci_testkit::preci_command();
        cmd.args(args)
            .current_dir(self.dir())
            .env("PRECI_CONFIG_DIR", self.outside.path())
            .env("PATH", std::env::join_paths(path).unwrap())
            .stdin(Stdio::null());
        for v in ["CLAUDECODE", "CODEX_SANDBOX", "CURSOR_AGENT", "PRECI_HUMAN"] {
            cmd.env_remove(v);
        }
        cmd.output().expect("run preci")
    }

    fn check(&self) -> Value {
        let out = self.preci(&["run", "--json"]);
        let report: Value =
            serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: {out:?}"));
        report["checks"][0].clone()
    }

    fn starts(&self) -> usize {
        let text = std::fs::read_to_string(self.outside("starts")).unwrap();
        text.lines().count()
    }

    /// How often the history says that something passed.
    fn passes(&self) -> i64 {
        let db = self.fx.repo.common_dir.join("preci").join("index.db");
        rusqlite::Connection::open(db)
            .unwrap()
            .query_row("SELECT COUNT(*) FROM history WHERE outcome = 1", [], |r| {
                r.get(0)
            })
            .unwrap()
    }
}

/// `file` and label of every failure.
fn labels(check: &Value) -> Vec<(String, String)> {
    let text = |f: &Value, key: &str| f[key].as_str().unwrap_or("").to_string();
    let failures = check["failures"].as_array().unwrap();
    failures
        .iter()
        .map(|f| (text(f, "file"), text(f, "novelty")))
        .collect()
}

#[test]
fn a_named_pass_in_the_second_try_is_flaky() {
    let env = Env::new(CI);
    let test = |failed| Some(junit(&[("a.test.js", "adds", failed)]));
    env.tries(&[(test(Some("expected 1")), 1), (test(None), 0)]);
    env.commit();
    let check = env.check();
    assert_eq!(check["status"], "passed", "{check:#}");
    assert_eq!(labels(&check)[0].1, "flaky", "{check:#}");
    assert_eq!(env.passes(), 1);
}

#[test]
fn a_test_that_fails_in_another_way_has_not_passed() {
    let env = Env::new(CI);
    let test = |failed| Some(junit(&[("a.test.js", "adds", Some(failed))]));
    env.tries(&[(test("connect ECONNREFUSED"), 1), (test("timed out"), 1)]);
    env.commit();
    let check = env.check();
    assert_eq!(check["status"], "failed");
    assert_ne!(labels(&check)[0].1, "flaky", "{check:#}");
    assert_eq!(env.passes(), 0);
}

#[test]
fn a_second_try_that_breaks_off_proves_nothing() {
    let env = Env::new(CI);
    let test = Some(junit(&[("a.test.js", "adds", Some("expected 1"))]));
    // Its report ends before the test, or there is none.
    let other = Some(junit(&[("b.test.js", "starts", Some("broken"))]));
    for second in [None, other] {
        env.tries(&[(test.clone(), 1), (second, 1)]);
        env.commit();
        let _ = std::fs::remove_file(env.outside("starts"));
        let check = env.check();
        assert_eq!(check["status"], "failed");
        assert_ne!(labels(&check)[0].1, "flaky", "{check:#}");
        assert_eq!(env.passes(), 0);
        env.fx.write("again.txt", "x\n");
    }
}

/// The unchanged command has passed, so the check has too. Which test did, nobody said.
#[test]
fn a_second_try_without_names_passes_without_a_label() {
    let env = Env::new(CI);
    let test = Some(junit(&[("a.test.js", "adds", Some("expected 1"))]));
    // A report that the second try writes anew. An old one would say nothing about it.
    env.tries(&[(test, 1), (Some(junit(&[])), 0)]);
    env.commit();
    let check = env.check();
    assert_eq!(check["status"], "passed", "{check:#}");
    assert!(
        labels(&check).iter().all(|(_, label)| label != "flaky"),
        "{check:#}"
    );
    assert_eq!(env.passes(), 0);
}

/// The check is green, and the failure of the first try must not look like one of now.
#[test]
fn a_pass_on_the_second_try_is_said_in_words_and_nothing_is_new() {
    let env = Env::new(CI);
    let test = Some(junit(&[("a.test.js", "adds", Some("expected 1"))]));
    env.tries(&[(test.clone(), 1), (Some(junit(&[])), 0)]);
    env.commit();
    let check = env.check();
    assert_eq!(check["status"], "passed", "{check:#}");
    assert_ne!(labels(&check)[0].1, "new", "{check:#}");
    env.fx.write("again.txt", "x\n");
    env.commit();
    let _ = std::fs::remove_file(env.outside("starts"));
    let out = env.preci(&["run"]);
    let said = String::from_utf8_lossy(&out.stdout);
    assert!(said.contains("passed on a second try"), "{said}");
    assert!(!said.contains("NEW"), "{said}");
}

/// Runs are counted, not tries: in the second run the test still gets its tries.
#[test]
fn three_tries_in_one_run_are_one_failure() {
    let env = Env::new(&CI.replace("rerun_failed: 1", "rerun_failed: 2"));
    let test = Some(junit(&[("a.test.js", "adds", Some("expected 1"))]));
    env.tries(&[(test, 1)]);
    env.commit();
    env.check();
    assert_eq!(env.starts(), 3, "the run and two more tries");
    env.check();
    assert_eq!(env.starts(), 6, "the second run tries again");
    env.check();
    assert_eq!(
        env.starts(),
        7,
        "in the third run it has failed three times"
    );
}

#[test]
fn one_of_two_tests_with_the_same_name_proves_nothing_for_the_other() {
    let env = Env::new("  unit:\n    run: [vitest, run]\n    kind: test\n    rerun_failed: 1\n");
    let (blog, slug) = ("app/blog/page.test.tsx", "app/[slug]/page.test.tsx");
    for file in [blog, slug] {
        env.fx.write(file, "x\n");
    }
    let test = |file, failed| (file, "renders", failed);
    let bad = Some("expected 1");
    let first = env.save("first.xml", &junit(&[test(blog, bad), test(slug, bad)]));
    // The tool found only one of them.
    let picked = env.save("picked.xml", &junit(&[test(blog, None)]));
    let whole = env.save("whole.xml", &junit(&[test(blog, None), test(slug, bad)]));
    env.vitest(&format!(
        "for a; do case $a in --outputFile*=*) to=${{a#*=}} ;; esac; done\nif [ $n = 1 ]; then cp '{first}' $to; exit 1; fi\ncase \"$*\" in *'.test.tsx'*|*' -t '*) cp '{picked}' $to; exit 0 ;; esac\ncp '{whole}' $to; exit 1"
    ));
    env.commit();
    let check = env.check();
    assert_eq!(check["status"], "failed", "{check:#}");
    let labels = labels(&check);
    assert!(
        labels.contains(&(blog.into(), "flaky".into())),
        "{labels:?}"
    );
    assert!(
        !labels.contains(&(slug.into(), "flaky".into())),
        "{labels:?}"
    );
}

/// With `shell: true` the parts of `run` become one text for a shell.
#[test]
fn a_name_from_the_output_never_gets_into_a_shell() {
    let env = Env::new(
        "  unit:\n    run: [vitest, run]\n    shell: true\n    kind: test\n    rerun_failed: 1\n    report: { format: junit, path: .preci/out/j.xml }\n",
    );
    let test = junit(&[("a.test.js", "a & echo x>pwned", Some("expected 1"))]);
    let from = env.save("bad.xml", &test);
    env.vitest(&format!("cp '{from}' .preci/out/j.xml; exit 1"));
    env.commit();
    env.check();
    let args = std::fs::read_to_string(env.outside("args")).unwrap();
    assert_eq!(args.lines().collect::<Vec<_>>(), ["run", "run"], "{args}");
}

/// `vitest` on PATH is `vitest.cmd` on Windows, which cmd reads.
#[cfg(windows)]
#[test]
fn a_program_that_is_a_cmd_file_gets_only_harmless_signs() {
    let env = Env::new(
        "  unit:\n    run: [vitest, run]\n    kind: test\n    rerun_failed: 1\n    report: { format: junit, path: .preci/out/j.xml }\n",
    );
    let test = junit(&[("a.test.js", "a & echo x>pwned", Some("expected 1"))]);
    let from = env.save("bad.xml", &test);
    env.vitest(&format!("cp '{from}' .preci/out/j.xml; exit 1"));
    env.commit();
    env.check();
    let args = std::fs::read_to_string(env.outside("args")).unwrap();
    let args: Vec<&str> = args.lines().collect();
    assert_eq!(args, ["run", "run a.test.js -t a.+echo.+x.+pwned"]);
}

/// The base has no such test, so it can't have passed there.
#[test]
fn a_test_that_did_not_run_on_the_base_is_not_called_new() {
    let env = Env::new(&CI.replace("rerun_failed: 1", "rerun_failed: 0"));
    let old = junit(&[("a.test.js", "old", None)]);
    let old = env.save("old.xml", &old);
    let bad = junit(&[
        ("a.test.js", "old", None),
        ("a.test.js", "adds", Some("expected 1")),
    ]);
    let bad = env.save("bad.xml", &bad);
    env.fx.write("a.test.js", "x\n");
    env.script(&format!(
        "mkdir -p .preci/out\nif [ -e change.txt ]; then cp '{bad}' .preci/out/j.xml; exit 1; fi\ncp '{old}' .preci/out/j.xml"
    ));
    env.branch();
    let check = env.check();
    assert_eq!(labels(&check)[0].1, "unknown", "{check:#}");
    assert_eq!(env.passes(), 0);
}

#[test]
fn a_test_that_passed_on_the_base_by_name_is_new() {
    let env = Env::new(&CI.replace("rerun_failed: 1", "rerun_failed: 0"));
    let good = env.save("good.xml", &junit(&[("a.test.js", "adds", None)]));
    let bad = junit(&[("a.test.js", "adds", Some("expected 1"))]);
    let bad = env.save("bad.xml", &bad);
    env.fx.write("a.test.js", "x\n");
    env.script(&format!(
        "mkdir -p .preci/out\nif [ -e change.txt ]; then cp '{bad}' .preci/out/j.xml; exit 1; fi\ncp '{good}' .preci/out/j.xml"
    ));
    env.branch();
    let check = env.check();
    assert_eq!(labels(&check)[0].1, "new", "{check:#}");
}

/// Build output is in no commit. That says nothing about the age of the test in it.
#[test]
fn a_built_test_file_is_compared_with_the_base() {
    let env = Env::new(&CI.replace("rerun_failed: 1", "rerun_failed: 0"));
    env.fx.write(".gitignore", "dist/\n");
    let bad = junit(&[("dist/a.test.js", "adds", Some("expected 1"))]);
    let bad = env.save("bad.xml", &bad);
    env.script(&format!(
        "mkdir -p dist .preci/out; echo x > dist/a.test.js\ncp '{bad}' .preci/out/j.xml; exit 1"
    ));
    env.branch();
    let check = env.check();
    assert_eq!(labels(&check)[0].1, "base_failing", "{check:#}");
}

/// `it.each([1, 2, 3])('works')`: three failures that look the same are one failure of one run.
#[test]
fn three_failures_of_one_name_still_get_a_second_try() {
    let env = Env::new(CI);
    let test = |failed| ("a.test.js", "works", failed);
    let bad = test(Some("expected 1"));
    env.tries(&[
        (Some(junit(&[bad, bad, bad])), 1),
        (Some(junit(&[test(None), test(None), test(None)])), 0),
    ]);
    env.commit();
    let check = env.check();
    assert_eq!(env.starts(), 2, "the run and a second try");
    assert_eq!(check["status"], "passed", "{check:#}");
    assert_eq!(labels(&check)[0].1, "flaky", "{check:#}");
}

fn has_python() -> bool {
    let found = Command::new("python").arg("--version").output();
    found.is_ok_and(|o| o.status.success())
}

const UNITTEST: &str =
    "  unit:\n    run: [python, -m, unittest]\n    kind: test\n    rerun_failed: 1\n";

/// Python runs `unittest.loader._FailedTest.test_shop` when asked, and it fails in another way.
#[test]
fn a_python_file_that_does_not_import_is_not_flaky() {
    if !has_python() {
        eprintln!("skipping: python is not installed");
        return;
    }
    let env = Env::new(UNITTEST);
    env.fx.write("test_shop.py", "import no_such_module\n");
    env.commit();
    let check = env.check();
    assert_eq!(check["status"], "failed", "{check:#}");
    assert_ne!(labels(&check)[0].1, "flaky", "{check:#}");
    assert_eq!(env.passes(), 0);
}

/// `unittest` prints a dot for a test that passes, and with `-v` its name.
#[test]
fn a_flaky_python_test_is_seen_by_its_name() {
    if !has_python() {
        eprintln!("skipping: python is not installed");
        return;
    }
    let env = Env::new(UNITTEST);
    let seen = slashed(&env.outside("seen"));
    env.fx.write(
        "test_shop.py",
        &format!(
            "import os, unittest\nclass T(unittest.TestCase):\n    def test_a(self):\n        first = not os.path.exists('{seen}')\n        open('{seen}', 'w').close()\n        for x in (1, 2):\n            with self.subTest(x=x):\n                self.assertFalse(first)\n    def test_b(self):\n        pass\n"
        ),
    );
    env.fx.write(".gitignore", "__pycache__/\n");
    env.commit();
    let check = env.check();
    assert_eq!(check["status"], "passed", "{check:#}");
    assert!(
        labels(&check).iter().all(|(_, label)| label == "flaky"),
        "{check:#}"
    );
}

/// Two values of one `subTest` fail in one test, and the selection finds that one test.
#[test]
fn values_of_a_sub_test_need_no_run_of_the_whole_check() {
    if !has_python() {
        eprintln!("skipping: python is not installed");
        return;
    }
    let env = Env::new(UNITTEST);
    let starts = slashed(&env.outside("starts"));
    env.fx.write(
        "test_shop.py",
        &format!(
            "import unittest\nopen('{starts}', 'a').write('x\\n')\nclass T(unittest.TestCase):\n    def test_a(self):\n        for x in (1, 2):\n            with self.subTest(x=x):\n                self.fail('no')\n"
        ),
    );
    env.fx.write(".gitignore", "__pycache__/\n");
    env.commit();
    assert_eq!(env.check()["status"], "failed");
    assert_eq!(env.starts(), 2, "the run and a second try");
}
