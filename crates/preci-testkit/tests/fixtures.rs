use std::process::Command;

use preci_testkit::fixture;

#[test]
fn fixture_has_base_commit() {
    let f = fixture("go-mod");
    let branch = Command::new("git")
        .arg("-C")
        .arg(&f.repo.root)
        .args(["rev-parse", "--abbrev-ref", "HEAD"])
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&branch.stdout).trim(), "main");
    let log = Command::new("git")
        .arg("-C")
        .arg(&f.repo.root)
        .args(["log", "--oneline"])
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&log.stdout).lines().count(), 1);
}

#[test]
fn overlays_copy_and_delete() {
    let f = fixture("node-vitest");
    let root = f.dir.path();
    let slug_test = root.join("src/util/slug.test.ts");
    assert!(slug_test.is_file());
    f.apply_break(true);
    assert!(
        !slug_test.exists(),
        "preci-delete marker must delete the file"
    );
    assert!(
        !root.join("src/util/slug.test.ts.preci-delete").exists(),
        "marker files are never copied"
    );
    let login = std::fs::read_to_string(root.join("src/auth/login.test.ts")).unwrap();
    assert!(login.lines().nth(43).unwrap().contains("it.skip("));
    f.apply_fix(true);
    assert!(slug_test.is_file());
    let log = Command::new("git")
        .arg("-C")
        .arg(&f.repo.root)
        .args(["log", "--format=%s"])
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&log.stdout)
            .lines()
            .collect::<Vec<_>>(),
        ["fix", "break", "base"]
    );
}

#[test]
fn write_creates_parent_dirs() {
    let f = fixture("empty");
    f.write("a/b/c.txt", "hi");
    assert_eq!(
        std::fs::read_to_string(f.dir.path().join("a/b/c.txt")).unwrap(),
        "hi"
    );
}

#[test]
fn every_fixture_has_base_readme_and_break() {
    for name in [
        "node-vitest",
        "python-pytest",
        "go-mod",
        "rust-cargo",
        "make-bin-ci",
        "gh-workflow",
        "empty",
    ] {
        let f = fixture(name);
        assert!(f.dir.path().join(".git").exists(), "{name}");
        eprintln!("{name}");
        f.apply_break(true);
    }
}

#[test]
fn fake_tool_exits_and_prints() {
    let out = Command::new(preci_testkit::fake_tool_path())
        .args(["--exit", "3", "--stdout-lines", "2", "--stderr-lines", "1"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(3));
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "stdout line 0\nstdout line 1\n"
    );
    assert_eq!(String::from_utf8_lossy(&out.stderr).trim(), "stderr line 0");
}

#[test]
fn fake_tool_emits_invalid_utf8_noise() {
    let out = Command::new(preci_testkit::fake_tool_path())
        .args(["--bytes", "300"])
        .output()
        .unwrap();
    assert_eq!(out.stdout.len(), 300);
    assert!(String::from_utf8(out.stdout).is_err());
}

#[test]
fn fake_tool_copies_files() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src.txt");
    std::fs::write(&src, "payload").unwrap();
    let dst = dir.path().join("dst.txt");
    let out = Command::new(preci_testkit::fake_tool_path())
        .arg("--write-file")
        .arg(&dst)
        .arg("--from")
        .arg(&src)
        .arg("--stdout-file")
        .arg(&src)
        .output()
        .unwrap();
    assert!(out.status.success());
    assert_eq!(std::fs::read_to_string(&dst).unwrap(), "payload");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "payload");
}

fn pid_alive(pid: u32) -> bool {
    if cfg!(windows) {
        let out = Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/NH"])
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).contains(&pid.to_string())
    } else {
        Command::new("kill")
            .args(["-0", &pid.to_string()])
            .output()
            .unwrap()
            .status
            .success()
    }
}

fn kill_pid(pid: u32) {
    if cfg!(windows) {
        let _ = Command::new("taskkill")
            .args(["/F", "/PID", &pid.to_string()])
            .output();
    } else {
        let _ = Command::new("kill").args(["-9", &pid.to_string()]).output();
    }
}

#[test]
fn fake_tool_reports_grandchild_pid() {
    let dir = tempfile::tempdir().unwrap();
    let pid_file = dir.path().join("pid");
    let mut parent = Command::new(preci_testkit::fake_tool_path())
        .args(["--spawn-child-sleep-ms", "20000", "--pid-file"])
        .arg(&pid_file)
        .spawn()
        .unwrap();
    let parent_pid = parent.id();
    assert!(parent.wait().unwrap().success());
    let pid: u32 = std::fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let alive = pid_alive(pid);
    kill_pid(pid);
    assert_ne!(pid, parent_pid);
    assert!(alive, "grandchild must outlive the parent");
}

#[test]
fn fake_tool_noise_is_invalid_utf8_even_when_tiny() {
    let out = Command::new(preci_testkit::fake_tool_path())
        .args(["--bytes", "1"])
        .output()
        .unwrap();
    assert_eq!(out.stdout.len(), 1);
    assert!(String::from_utf8(out.stdout).is_err());
}

#[test]
fn fixtures_have_identity_and_ignore_preci_dir() {
    for name in [
        "node-vitest",
        "python-pytest",
        "go-mod",
        "rust-cargo",
        "make-bin-ci",
        "gh-workflow",
        "empty",
    ] {
        let f = fixture(name);
        // Plain `git commit` works without a global identity.
        f.write("note.txt", "x");
        let ok = |args: &[&str]| {
            Command::new("git")
                .arg("-C")
                .arg(&f.repo.root)
                .args(args)
                .env("GIT_CONFIG_GLOBAL", "/nonexistent")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env_remove("GIT_AUTHOR_NAME")
                .env_remove("EMAIL")
                .output()
                .unwrap()
        };
        assert!(ok(&["add", "-A"]).status.success());
        let c = ok(&["commit", "-q", "-m", "x"]);
        assert!(
            c.status.success(),
            "{name}: {}",
            String::from_utf8_lossy(&c.stderr)
        );
        // Report files from later tasks are ignored.
        f.write(".preci/out/report.json", "{}");
        let st = ok(&["status", "--porcelain"]);
        assert!(
            st.stdout.is_empty(),
            "{name}: {}",
            String::from_utf8_lossy(&st.stdout)
        );
    }
}

mod node {
    use super::*;
    use serde_json::Value;

    fn node(f: &preci_testkit::FixtureRepo, args: &[&str]) -> (i32, String) {
        let out = Command::new("node")
            .args(args)
            .current_dir(f.dir.path())
            .output()
            .unwrap();
        (
            out.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&out.stdout).into_owned(),
        )
    }

    /// (full test name, status, file-relative line, first message line) for every test case.
    fn vitest(f: &preci_testkit::FixtureRepo) -> Vec<(String, String, u64, String)> {
        let (_, stdout) = node(
            f,
            &["node_modules/vitest/vitest.mjs", "run", "--reporter=json"],
        );
        let json: Value = serde_json::from_str(&stdout).expect("vitest json");
        let mut rows = Vec::new();
        for file in json["testResults"].as_array().unwrap() {
            for t in file["assertionResults"].as_array().unwrap() {
                rows.push((
                    t["fullName"].as_str().unwrap().to_string(),
                    t["status"].as_str().unwrap().to_string(),
                    t["location"]["line"].as_u64().unwrap_or(0),
                    t["failureMessages"][0].as_str().unwrap_or("").to_string(),
                ));
            }
        }
        rows.sort();
        rows
    }

    fn failing(rows: &[(String, String, u64, String)]) -> Vec<&str> {
        rows.iter()
            .filter(|r| r.1 == "failed")
            .map(|r| r.0.as_str())
            .collect()
    }

    /// (file suffix, line) of every eslint `no-unused-vars` error.
    fn eslint(f: &preci_testkit::FixtureRepo) -> Vec<(String, u64)> {
        let (_, stdout) = node(f, &["node_modules/eslint/bin/eslint.js", ".", "-f", "json"]);
        let json: Value = serde_json::from_str(&stdout).expect("eslint json");
        let mut rows = Vec::new();
        for file in json.as_array().unwrap() {
            for m in file["messages"].as_array().unwrap() {
                assert_eq!(m["ruleId"], "no-unused-vars", "{m}");
                let path = file["filePath"].as_str().unwrap().replace('\\', "/");
                let rel = path.split("/src/").last().unwrap().to_string();
                rows.push((format!("src/{rel}"), m["line"].as_u64().unwrap()));
            }
        }
        rows.sort();
        rows
    }

    #[test]
    fn npm_install_is_safe_from_many_threads() {
        let fixtures: Vec<_> = (0..4).map(|_| fixture("node-vitest")).collect();
        if !fixtures[0].npm_install() {
            eprintln!("npm not found; skipping");
            return;
        }
        let handles: Vec<_> = fixtures
            .into_iter()
            .map(|f| {
                std::thread::spawn(move || {
                    assert!(f.npm_install());
                    f.dir
                        .path()
                        .join("node_modules/vitest/package.json")
                        .is_file()
                })
            })
            .collect();
        for h in handles {
            assert!(
                h.join().unwrap(),
                "node_modules must be linked and populated"
            );
        }
    }

    #[test]
    fn node_vitest_base_break_fix() {
        let f = fixture("node-vitest");
        if !f.npm_install() {
            eprintln!("npm not found; skipping");
            return;
        }
        // Linked once; a second call is a no-op.
        assert!(f.npm_install());

        let base = vitest(&f);
        assert_eq!(failing(&base), ["billing rounds cents"]);
        assert!(eslint(&f).is_empty());
        let base_count = base.len();

        f.apply_break(true);
        let broken = vitest(&f);
        assert_eq!(
            failing(&broken),
            ["auth rejects expired token", "billing rounds cents"]
        );
        let expired = broken
            .iter()
            .find(|r| r.0 == "auth rejects expired token")
            .unwrap();
        assert_eq!(expired.2, 58);
        assert!(
            expired.3.starts_with("Error: expected 401"),
            "{}",
            expired.3
        );
        let skipped: Vec<_> = broken.iter().filter(|r| r.1 == "skipped").collect();
        assert_eq!(skipped.len(), 1);
        assert_eq!(skipped[0].0, "auth refreshes session");
        assert_eq!(skipped[0].2, 44);
        assert_eq!(broken.len(), base_count - 1, "exactly one test deleted");
        assert_eq!(
            eslint(&f),
            [
                ("src/api/user.ts".to_string(), 12),
                ("src/api/user.ts".to_string(), 19),
                ("src/api/user.ts".to_string(), 33),
            ]
        );

        f.apply_fix(true);
        let fixed = vitest(&f);
        assert_eq!(failing(&fixed), ["billing rounds cents"]);
        assert_eq!(fixed.len(), base_count);
        assert!(fixed.iter().all(|r| r.1 != "skipped"));
        assert!(eslint(&f).is_empty());
    }
}

mod toolchains {
    use super::*;

    /// Run `program args` in the fixture; `None` when the program is not installed.
    fn run(f: &preci_testkit::FixtureRepo, program: &str, args: &[&str]) -> Option<(bool, String)> {
        let out = Command::new(program)
            .args(args)
            .current_dir(f.dir.path())
            .output()
            .ok()?;
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        Some((out.status.success(), text))
    }

    /// Base passes; break fails with exactly `failing` named in the output.
    fn check(name: &str, program: &str, args: &[&str], failing: &str, summary: &str) {
        let f = fixture(name);
        let Some((ok, text)) = run(&f, program, args) else {
            eprintln!("{program} not installed; skipping {name}");
            return;
        };
        assert!(ok, "{name} base should pass:\n{text}");
        f.apply_break(true);
        let (ok, text) = run(&f, program, args).unwrap();
        assert!(!ok, "{name} break should fail:\n{text}");
        assert!(text.contains(failing), "{name}: missing {failing}:\n{text}");
        assert!(text.contains(summary), "{name}: missing {summary}:\n{text}");
        f.apply_fix(true);
        assert!(run(&f, program, args).unwrap().0, "{name} fix should pass");
    }

    #[test]
    fn python_pytest_break_has_one_failure() {
        let py = if cfg!(windows) { "python" } else { "python3" };
        let Some((true, _)) = run(&fixture("empty"), py, &["-m", "pytest", "--version"]) else {
            eprintln!("pytest not installed; skipping");
            return;
        };
        check(
            "python-pytest",
            py,
            &["-m", "pytest", "-q"],
            "test_slugify",
            "1 failed, 1 passed",
        );
    }

    #[test]
    fn rust_cargo_break_has_one_failure() {
        check(
            "rust-cargo",
            "cargo",
            &["test", "-q", "--offline"],
            "tests::adds",
            "1 failed",
        );
    }

    #[test]
    fn go_mod_break_has_one_failure() {
        check("go-mod", "go", &["test", "./..."], "TestAdd", "FAIL");
    }

    #[test]
    fn make_bin_ci_break_fails_and_fix_passes() {
        let f = fixture("make-bin-ci");
        let Some((ok, text)) = run(&f, "sh", &["bin/ci"]) else {
            eprintln!("sh not installed; skipping");
            return;
        };
        assert!(ok && text.contains("all checks passed"), "{text}");
        f.apply_break(true);
        let (ok, text) = run(&f, "sh", &["bin/ci"]).unwrap();
        assert!(!ok && text.contains("FAIL check 'widget-test'"), "{text}");
        f.apply_fix(true);
        assert!(run(&f, "sh", &["bin/ci"]).unwrap().0);
    }
}

/// Run by `fixture_git_ignores_the_callers_git_environment`, in a process with a hostile one.
#[test]
#[ignore = "helper for fixture_git_ignores_the_callers_git_environment"]
fn fixture_in_a_hostile_environment() {
    fixture("go-mod").apply_break(true);
}

#[test]
fn fixture_git_ignores_the_callers_git_environment() {
    let dir = tempfile::tempdir().unwrap();
    // The repo a git hook would be running in.
    let decoy = dir.path().join("decoy");
    let init = Command::new("git")
        .args(["init", "-q"])
        .arg(&decoy)
        .env_remove("GIT_DIR")
        .status()
        .unwrap();
    assert!(init.success());
    let config = std::fs::read(decoy.join(".git/config")).unwrap();
    // A user's global config that would break a commit.
    let hooks = dir.path().join("hooks");
    std::fs::create_dir(&hooks).unwrap();
    let hook = hooks.join("commit-msg");
    std::fs::write(&hook, "#!/bin/sh\nexit 1\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let global = dir.path().join("gitconfig");
    let hooks = hooks.to_str().unwrap().replace('\\', "/");
    std::fs::write(&global, format!("[core]\n\thooksPath = {hooks}\n")).unwrap();

    let out = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "fixture_in_a_hostile_environment", "--ignored"])
        .env("GIT_DIR", decoy.join(".git"))
        .env("GIT_CONFIG_GLOBAL", &global)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    assert_eq!(std::fs::read(decoy.join(".git/config")).unwrap(), config);
    assert!(!decoy.join(".git/index").exists(), "the decoy was used");
}
