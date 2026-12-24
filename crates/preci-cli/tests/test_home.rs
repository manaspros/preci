//! No test may read or write the real home folder. Tests start preci (and git, whose hooks start
//! preci) through `preci_testkit`, which points every folder preci uses at a throwaway one. Two
//! things keep it that way: preci itself refuses to run when one of them is elsewhere, and the
//! scan below finds tests that go around the helper.

use std::path::{Path, PathBuf};

use preci_testkit::preci_command;

#[cfg(debug_assertions)]
#[test]
fn preci_refuses_a_folder_outside_the_test_root() {
    let root = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let vars = [
        "PRECI_HOME",
        "HOME",
        "USERPROFILE",
        "PRECI_CONFIG_DIR",
        "CLAUDE_CONFIG_DIR",
        "CODEX_HOME",
    ];
    let start = |wrong: Option<&str>| {
        let mut cmd = preci_command();
        cmd.args(["add", "guard"])
            .current_dir(root.path())
            .env("PRECI_TEST_ROOT", root.path());
        for var in vars {
            let inside = root.path().join(var);
            let outside = outside.path().join(var);
            cmd.env(var, if wrong == Some(var) { outside } else { inside });
        }
        cmd.output().unwrap()
    };
    assert!(start(None).status.success(), "{:?}", start(None));
    for var in vars {
        let out = start(Some(var));
        let err = String::from_utf8_lossy(&out.stderr).into_owned();
        assert_eq!(out.status.code(), Some(70), "{var}: {out:?}");
        assert!(err.contains("preci_testkit::preci_command"), "{var}: {err}");
        let path = outside.path().join(var);
        assert!(err.contains(&path.display().to_string()), "{var}: {err}");
    }
    assert_eq!(std::fs::read_dir(outside.path()).unwrap().count(), 0);
}

/// What would happen if a test forgot every variable that moves the home folder.
#[cfg(all(debug_assertions, windows))]
#[test]
fn preci_refuses_the_real_home() {
    let out = preci_command()
        .arg("status")
        .env_remove("PRECI_HOME")
        .env_remove("USERPROFILE")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(70), "{out:?}");
}

/// The variable that moves the home folder for `claude` and other programs moves it for preci,
/// and a relative one counts for nothing. So does the one for the config folder.
#[test]
fn preci_uses_the_home_and_config_folder_that_the_environment_names() {
    let root = tempfile::tempdir().unwrap();
    let (home, config) = (root.path().join("home"), root.path().join("config"));
    std::fs::create_dir_all(&home).unwrap();
    let mut cmd = preci_command();
    cmd.args(["add", "cursor"])
        .current_dir(root.path())
        .env_remove("PRECI_HOME")
        .env_remove("PRECI_CONFIG_DIR")
        .env_remove("CLAUDE_CONFIG_DIR")
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .env("XDG_CONFIG_HOME", &config)
        .env("APPDATA", &config);
    let out = cmd.output().unwrap();
    assert!(out.status.success(), "{out:?}");
    assert!(home.join(".cursor").join("hooks.json").is_file());
    let config = if cfg!(target_os = "macos") {
        home.join("Library").join("Application Support")
    } else {
        config
    };
    assert!(config.join("preci").join("installed.json").is_file());
}

/// The lines of `source` that start preci, or a program that could be preci or run its hooks,
/// without the helper. `strict` is for the tests that do start preci.
fn around_the_helper(source: &str, strict: bool) -> Vec<usize> {
    let mut found = Vec::new();
    let mut flag = |at: usize| found.push(source[..at].matches('\n').count() + 1);
    // With the closing quote: preci-server is another program, and has no home folder.
    for name in ["cargo_bin", "CARGO_BIN_EXE_preci\""] {
        source.match_indices(name).for_each(|(at, _)| flag(at));
    }
    if strict {
        for call in ["Command::new(", "Cmd::new("] {
            for (at, _) in source.match_indices(call) {
                // Only a program named on the spot is known not to be preci.
                let program = source[at + call.len()..].trim_start();
                let named = program.strip_prefix('"').and_then(|p| p.split('"').next());
                if named.is_none_or(|p| p == "git" || p.contains("preci")) {
                    flag(at);
                }
            }
        }
    }
    found.sort_unstable();
    found.dedup();
    found
}

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries {
        let path = entry.unwrap().path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

#[test]
fn every_test_starts_preci_through_the_helper() {
    let workspace = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut files = Vec::new();
    rust_files(&workspace.join("tests"), &mut files);
    for krate in std::fs::read_dir(workspace.join("crates")).unwrap() {
        rust_files(&krate.unwrap().path().join("tests"), &mut files);
    }
    let mut bad = Vec::new();
    let mut strict_files = 0;
    for file in &files {
        // This file holds the patterns themselves.
        if file.file_name().unwrap() == "test_home.rs" {
            continue;
        }
        let source = std::fs::read_to_string(file).unwrap();
        let shown = file.display().to_string().replace('\\', "/");
        let strict = shown.contains("preci-cli/tests/")
            || shown.contains("/tests/e2e/")
            || ["preci_exe()", "built_preci()", "preci_command()"]
                .iter()
                .any(|helper| source.contains(helper));
        strict_files += usize::from(strict);
        for line in around_the_helper(&source, strict) {
            bad.push(format!("{shown}:{line}"));
        }
    }
    assert!(strict_files > 12, "the scan looked at {strict_files} files");
    assert!(
        bad.is_empty(),
        "these could start preci with the real home folder. Use preci_testkit::preci_command(), \
         or preci_testkit::sandboxed(program) for git and copies of preci:\n{}",
        bad.join("\n")
    );
}

#[test]
fn the_scan_finds_every_way_around_the_helper() {
    for (source, strict, lines) in [
        (
            "\nCommand::new(assert_cmd::cargo::cargo_bin(\"preci\"))",
            false,
            1,
        ),
        ("Cmd::cargo_bin(\"preci\")", false, 1),
        ("env!(\"CARGO_BIN_EXE_preci\")", false, 1),
        ("env!(\"CARGO_BIN_EXE_preci-server\")", false, 0),
        ("Command::new(&exe)", true, 1),
        ("Command::new(\n    preci_exe(),\n)", true, 1),
        ("Command::new(\"git\")\nCommand::new(\"preci\")", true, 2),
        ("Command::new(\"node\")\nsandboxed(\"git\")", true, 0),
        ("Command::new(fake_tool_path())", false, 0),
    ] {
        assert_eq!(around_the_helper(source, strict).len(), lines, "{source}");
    }
}
