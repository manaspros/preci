//! Checks with a `cwd`: every reported file is relative to the repo root, while the tool itself
//! still gets paths relative to the folder it runs in.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use preci_testkit::{FixtureRepo, fixture};
use serde_json::{Value, json};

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
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn slashed(p: &Path) -> String {
    p.to_string_lossy().replace('\\', "/")
}

/// Sets `$here` to the check's folder in the form native tools print.
const HERE: &str = "here=$(pwd -W 2>/dev/null || pwd -P)";

fn junit(file: &str) -> String {
    format!(
        "<testsuites><testsuite name=\"s\" tests=\"1\" failures=\"1\"><testcase classname=\"\" name=\"adds\" file=\"{file}\" line=\"3\"><failure message=\"expected 2\">expected 2</failure></testcase></testsuite></testsuites>"
    )
}

impl Env {
    fn new(checks: &str) -> Env {
        let env = Env {
            fx: fixture("empty"),
            outside: tempfile::tempdir().unwrap(),
        };
        env.fx.write(
            ".preci.yml",
            &format!("version: 1\nmode: block\nguard: warn\nchecks:\n{checks}"),
        );
        env
    }

    fn dir(&self) -> &Path {
        self.fx.dir.path()
    }

    fn outside(&self, name: &str) -> PathBuf {
        self.outside.path().join(name)
    }

    fn script(&self, rel: &str, body: &str) {
        self.fx.write(rel, &format!("#!/bin/sh\n{body}\n"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(self.dir().join(rel), std::fs::Permissions::from_mode(0o755))
                .unwrap();
        }
    }

    fn commit(&self, message: &str) {
        git(self.dir(), &["add", "-A"]);
        git(self.dir(), &["commit", "-q", "-m", message]);
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut path = vec![self.outside("tools")];
        path.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap()));
        let path = std::env::join_paths(path).unwrap();
        let mut cmd = preci_testkit::preci_command();
        cmd.args(args)
            .current_dir(self.dir())
            .env("PRECI_CONFIG_DIR", self.outside.path())
            .env("PATH", path)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for v in [
            "CLAUDECODE",
            "CODEX_SANDBOX",
            "CURSOR_AGENT",
            "COPILOT_AGENT",
            "PRECI_HUMAN",
        ] {
            cmd.env_remove(v);
        }
        cmd
    }

    fn preci(&self, args: &[&str]) -> Output {
        self.command(args).output().expect("run preci")
    }

    fn text(&self, args: &[&str]) -> String {
        String::from_utf8_lossy(&self.preci(args).stdout).into_owned()
    }

    fn json_run(&self) -> Value {
        let out = self.preci(&["run", "--json"]);
        serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: {out:?}"))
    }
}

/// The only failure of the check `name`.
fn failure<'a>(report: &'a Value, name: &str) -> &'a Value {
    let check = report["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == name)
        .unwrap_or_else(|| panic!("no check {name}: {report}"));
    let failures = check["failures"].as_array().unwrap();
    assert_eq!(failures.len(), 1, "{check:#}");
    &failures[0]
}

/// One check in `packages/a` whose script writes a JUnit report naming `file`.
fn junit_check(file: &str) -> Env {
    let env = Env::new(
        "  unit:\n    run: [bin/ci]\n    kind: test\n    cwd: packages/a\n    rerun_failed: 0\n    report: { format: junit, path: out.xml }\n",
    );
    env.script(
        "packages/a/bin/ci",
        &format!("{HERE}\ncat > out.xml <<EOF\n{}\nEOF\nexit 1", junit(file)),
    );
    env
}

#[test]
fn every_kind_of_output_is_reported_from_the_repo_root() {
    let env = Env::new(
        "  junit:\n    run: [bin/junit]\n    kind: test\n    cwd: packages/a\n    rerun_failed: 0\n    report: { format: junit, path: out.xml }\n\
         \x20 eslint:\n    run: [bin/eslint-report]\n    kind: lint\n    cwd: packages/a\n    report: { format: eslint-json, path: lint.json }\n\
         \x20 tsc:\n    run: [bin/types]\n    kind: typecheck\n    cwd: packages/a\n    parser: tsc\n\
         \x20 plain:\n    run: [bin/plain]\n    kind: other\n    cwd: packages/a\n",
    );
    for f in ["t.test.ts", "lint.ts", "types.ts", "plain.ts"] {
        env.fx.write(&format!("packages/a/src/{f}"), "x\n");
    }
    env.script(
        "packages/a/bin/junit",
        &format!(
            "cat > out.xml <<EOF\n{}\nEOF\nexit 1",
            junit("src/t.test.ts")
        ),
    );
    env.script(
        "packages/a/bin/eslint-report",
        &format!(
            "{HERE}\ncat > lint.json <<EOF\n[{{\"filePath\":\"$here/src/lint.ts\",\"messages\":[{{\"ruleId\":\"no-var\",\"severity\":2,\"message\":\"no var\",\"line\":3}}]}}]\nEOF\nexit 1"
        ),
    );
    env.script(
        "packages/a/bin/types",
        "echo 'src/types.ts(3,1): error TS2322: wrong type'\nexit 2",
    );
    env.script(
        "packages/a/bin/plain",
        "echo 'error: broken at src/plain.ts:3'\nexit 1",
    );
    env.commit("red");

    let digest = env.text(&["run", "--agent"]);
    let report = env.json_run();
    let status = env.text(&["digest"]);
    for (check, file) in [
        ("junit", "packages/a/src/t.test.ts"),
        ("eslint", "packages/a/src/lint.ts"),
        ("tsc", "packages/a/src/types.ts"),
        ("plain", "packages/a/src/plain.ts"),
    ] {
        assert_eq!(failure(&report, check)["file"], file, "{report:#}");
        assert_eq!(failure(&report, check)["line"], 3);
        assert!(digest.contains(file), "no {file}: {digest}");
        assert!(status.contains(file), "no {file}: {status}");
    }
}

#[test]
fn the_folder_of_the_check_wins_over_the_repo_root() {
    let env = junit_check("src/x.ts");
    env.fx.write("src/x.ts", "root\n");
    env.commit("root only");
    assert_eq!(failure(&env.json_run(), "unit")["file"], "src/x.ts");

    env.fx.write("packages/a/src/x.ts", "a\n");
    env.commit("both");
    assert_eq!(
        failure(&env.json_run(), "unit")["file"],
        "packages/a/src/x.ts"
    );
}

#[test]
fn files_elsewhere_in_the_repo_and_unknown_files() {
    for (printed, want) in [
        ("../b/src/y.ts", "packages/b/src/y.ts"),
        ("$here/../b/src/y.ts", "packages/b/src/y.ts"),
        ("packages/b/src/y.ts", "packages/b/src/y.ts"),
        ("src/gone.ts", "src/gone.ts"),
        ("/no/such/place/z.ts", "/no/such/place/z.ts"),
    ] {
        let env = junit_check(printed);
        env.fx.write("packages/b/src/y.ts", "b\n");
        env.commit("red");
        assert_eq!(
            failure(&env.json_run(), "unit")["file"],
            want,
            "printed {printed}"
        );
    }
}

/// A stand-in for vitest on PATH: writes its arguments down and its report where `--outputFile`
/// says, and fails only while `fails` holds.
fn fake_vitest(env: &Env, file: &str, fails: &str) {
    let tools = env.outside("tools");
    std::fs::create_dir_all(&tools).unwrap();
    let script = tools.join("vitest");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\n{HERE}\necho \"$*\" >> '{}'\nfor a; do case \"$a\" in --outputFile=*) out=${{a#*=}} ;; esac; done\nif {fails}; then\ncat > \"$out\" <<EOF\n{}\nEOF\nexit 1\nfi\n\
             echo '<testsuites><testsuite name=\"s\" tests=\"1\"><testcase classname=\"\" name=\"adds\"/></testsuite></testsuites>' > \"$out\"\n",
            slashed(&env.outside("args")),
            junit(file)
        ),
    )
    .unwrap();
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
        std::fs::write(
            tools.join("vitest.cmd"),
            format!("@\"{git}/../../../usr/bin/sh.exe\" \"%~dp0vitest\" %*\r\n"),
        )
        .unwrap();
    }
}

const VITEST: &str =
    "  unit:\n    run: [vitest, run]\n    kind: test\n    cwd: packages/a\n    rerun_failed: 1\n";

#[test]
fn a_rerun_selects_tests_with_paths_from_the_folder_of_the_check() {
    for (printed, selected) in [
        ("src/x.test.ts", " src/x.test.ts -t "),
        ("../b/y.test.ts", " ../b/y.test.ts -t "),
    ] {
        let env = Env::new(VITEST);
        env.fx.write("packages/a/src/x.test.ts", "x\n");
        env.fx.write("packages/b/y.test.ts", "y\n");
        let seen = slashed(&env.outside("seen"));
        fake_vitest(
            &env,
            printed,
            &format!("[ ! -e '{seen}' ] && touch '{seen}'"),
        );
        env.commit("flaky");
        let out = env.preci(&["run", "--agent"]);
        assert_eq!(out.status.code(), Some(0), "{out:?}");
        let args = std::fs::read_to_string(env.outside("args")).unwrap();
        // Each run has a report of its own.
        let reports: HashSet<&str> = args
            .split_whitespace()
            .filter(|a| a.starts_with("--outputFile="))
            .collect();
        assert_eq!(reports.len(), 3, "{args}");
        let lines: Vec<&str> = args.lines().collect();
        // The failing test by itself, and then everything once more.
        assert_eq!(lines.len(), 3, "{args}");
        assert!(lines[1].contains(selected), "{args}");
        let but_the_report = |line: &str| -> Vec<String> {
            let args = line.split(' ').filter(|a| !a.starts_with("--outputFile="));
            args.map(String::from).collect()
        };
        assert_eq!(but_the_report(lines[2]), but_the_report(lines[0]));
    }
}

/// With `--bail` the first run stops at the first failure, so a test that is really broken shows
/// only once the flaky one has passed.
#[test]
fn a_test_that_bail_left_out_still_fails_the_check() {
    let env = Env::new(VITEST);
    env.fx.write("packages/a/src/x.test.ts", "x\n");
    env.fx.write("packages/a/src/broken.test.ts", "b\n");
    let seen = slashed(&env.outside("seen"));
    fake_vitest(
        &env,
        "src/$f.test.ts",
        &format!(
            "case \"$*\" in *' -t '*) false ;; *) if [ -e '{seen}' ]; then f=broken; else f=x; touch '{seen}'; fi ;; esac"
        ),
    );
    env.commit("flaky");
    let report = env.json_run();
    let check = &report["checks"][0];
    assert_eq!(check["status"], "failed", "{report}");
    let failures: Vec<(&str, &str)> = check["failures"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| (f["file"].as_str().unwrap(), f["novelty"].as_str().unwrap()))
        .collect();
    assert_eq!(failures.len(), 2, "{report}");
    assert_eq!(failures[0], ("packages/a/src/x.test.ts", "flaky"));
    assert_eq!(failures[1].0, "packages/a/src/broken.test.ts");
    assert_ne!(failures[1].1, "flaky");
}

#[test]
fn a_failure_the_base_has_too_is_recognised_in_another_checkout() {
    // Relative to the check's folder, absolute inside it, and absolute elsewhere in the repo.
    for (printed, want) in [
        ("src/x.test.ts", "packages/a/src/x.test.ts"),
        ("$here/src/x.test.ts", "packages/a/src/x.test.ts"),
        ("${here%/a}/b/y.test.ts", "packages/b/y.test.ts"),
    ] {
        let env = Env::new(VITEST);
        env.fx.write("packages/a/src/x.test.ts", "x\n");
        env.fx.write("packages/b/y.test.ts", "y\n");
        fake_vitest(&env, printed, "true");
        env.commit("red");
        git(
            env.dir(),
            &["update-ref", "refs/remotes/origin/main", "HEAD"],
        );
        git(env.dir(), &["checkout", "-q", "-b", "feature"]);
        env.fx.write("packages/a/src/new.ts", "n\n");
        env.commit("change");

        let out = env.preci(&["run", "--agent"]);
        let digest = String::from_utf8_lossy(&out.stdout).into_owned();
        assert!(digest.contains("BASE-FAILING"), "{printed}: {digest}");
        // The probe ran only this test, from the folder of the check.
        let args = std::fs::read_to_string(env.outside("args")).unwrap();
        assert!(
            args.lines().last().unwrap().contains(".test.ts -t "),
            "{args}"
        );
        assert!(!args.contains("packages/"), "{args}");
        let f = env.json_run();
        assert_eq!(failure(&f, "unit")["novelty"], json!("base_failing"));
        assert_eq!(failure(&f, "unit")["file"], want);
    }
}

/// History is filed under fingerprints, so an upgrade must not change them. These values come
/// from the version before paths were made relative to the repo root.
#[test]
fn fingerprints_are_the_ones_older_versions_stored() {
    for (cwd, printed, want) in [
        ("", "src/x.ts", "9638483a8ec1ad99"),
        ("", "$here/src/x.ts", "9638483a8ec1ad99"),
        ("", "src/../src/x.ts", "0e446c63ded96f43"),
        ("", "src/gone.ts", "52bb2884c4a60f3e"),
        ("packages/a", "src/x.ts", "9638483a8ec1ad99"),
        ("packages/a", "$here/src/x.ts", "9638483a8ec1ad99"),
    ] {
        let line = if cwd.is_empty() {
            String::new()
        } else {
            format!("    cwd: {cwd}\n")
        };
        let env = Env::new(&format!(
            "  unit:\n    run: [bin/ci]\n    kind: test\n{line}    rerun_failed: 0\n    report: {{ format: junit, path: out.xml }}\n"
        ));
        let at = |rel: &str| Path::new(cwd).join(rel).to_string_lossy().into_owned();
        env.fx.write(&at("src/x.ts"), "x\n");
        env.script(
            &at("bin/ci"),
            &format!(
                "{HERE}\ncat > out.xml <<EOF\n{}\nEOF\nexit 1",
                junit(printed)
            ),
        );
        env.commit("red");
        let report = env.json_run();
        assert_eq!(
            failure(&report, "unit")["fingerprint"],
            want,
            "cwd {cwd:?}, printed {printed}"
        );
    }
}
