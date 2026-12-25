//! Every process preci starts must be free of the variables git sets for one repository.

use std::path::{Path, PathBuf};
use std::process::Command;

use preci_core::proc::{REPO_LOCAL_VARS, SETTINGS_VARS, clear_repo_env, command};

/// A newer git may add a variable; this test then names it.
#[test]
fn the_list_covers_what_the_installed_git_calls_repo_local() {
    let out = Command::new("git")
        .args(["rev-parse", "--local-env-vars"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let text = String::from_utf8(out.stdout).unwrap();
    let missing: Vec<&str> = text
        .split_whitespace()
        .filter(|v| !REPO_LOCAL_VARS.contains(v) && !SETTINGS_VARS.contains(v))
        .collect();
    assert!(text.contains("GIT_DIR"), "{text}");
    assert!(missing.is_empty(), "add to REPO_LOCAL_VARS: {missing:?}");
}

#[test]
fn both_helpers_unset_every_variable_for_the_child() {
    let mut cleared = Command::new("git");
    clear_repo_env(&mut cleared);
    for cmd in [command("git"), cleared] {
        for var in REPO_LOCAL_VARS {
            assert!(
                cmd.get_envs().any(|(k, v)| k == *var && v.is_none()),
                "{var} is not removed"
            );
        }
        // Settings are not a repo location.
        assert!(cmd.get_envs().all(|(k, _)| {
            let name = k.to_string_lossy();
            name == "GIT_CONFIG" || !name.starts_with("GIT_CONFIG")
        }));
    }
}

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

/// The source files of the product, without the unit tests at their ends.
fn product() -> Vec<(PathBuf, String)> {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let mut files = Vec::new();
    for krate in std::fs::read_dir(crates).unwrap() {
        let krate = krate.unwrap().path();
        let name = krate.file_name().unwrap().to_string_lossy().into_owned();
        // Test tools, not product code.
        if matches!(name.as_str(), "preci-testkit" | "preci-fake-tool") {
            continue;
        }
        if krate.join("src").is_dir() {
            rust_files(&krate.join("src"), &mut files);
        }
    }
    assert!(files.len() > 30, "found only {} files", files.len());
    files
        .into_iter()
        .map(|file| {
            let text = std::fs::read_to_string(&file).unwrap();
            // Unit tests sit at the end of a file and may start what they like.
            let product = text.split("mod tests {").next().unwrap().to_string();
            (file, product)
        })
        .collect()
}

/// git, gh and the version probes are started with `preci_core::proc::Held`, so that one that
/// never starts does not stop preci and none stays when preci ends.
#[test]
fn product_code_starts_its_programs_in_one_place() {
    // The place itself, checks (they have jobs and groups of their own), and programs that no
    // push starts.
    let elsewhere = [
        "preci-core/src/proc.rs",
        "preci-core/src/proc/held.rs",
        "preci-core/src/proc/held_unix.rs",
        "preci-runner/src/process.rs",
        "preci-runner/src/machine.rs",
        "preci-runner/src/watch.rs",
        "preci-runner/src/win32.rs",
        "preci-client/src/login.rs",
        "preci-agents/src/lib.rs",
    ];
    let mut bad = Vec::new();
    for (file, text) in product() {
        // A module named `tests` is one of unit tests.
        if file.ends_with("tests.rs") || elsewhere.iter().any(|e| file.ends_with(e)) {
            continue;
        }
        let lines: Vec<&str> = text.lines().collect();
        for (i, line) in lines.iter().enumerate() {
            // Another library's child, such as one of tokio, is taken in right after its start.
            let adopted = lines
                .iter()
                .skip(i)
                .take(4)
                .any(|l| l.contains("map(adopt)"));
            if (line.contains(".output()") || line.contains(".spawn()")) && !adopted {
                bad.push(format!("{}:{}", file.display(), i + 1));
            }
        }
    }
    assert!(
        bad.is_empty(),
        "use `held_output` or `held_spawn` here:\n{}",
        bad.join("\n")
    );
}

/// Product code starts processes through `preci_core::proc::command`, or calls `clear_repo_env`
/// on the line after it builds the command some other way.
#[test]
fn product_code_never_starts_a_process_without_clearing_them() {
    let mut bad = Vec::new();
    for (file, product) in product() {
        if file.ends_with("preci-core/src/proc.rs") {
            continue;
        }
        let lines: Vec<&str> = product.lines().collect();
        for (i, line) in lines.iter().enumerate() {
            let starts = !line.trim_start().starts_with("//")
                && (line.contains("Command::new(") || line.contains("CommandWrap::with_new("));
            let cleared = lines
                .get(i + 1)
                .is_some_and(|l| l.contains("clear_repo_env("));
            if starts && !cleared {
                bad.push(format!("{}:{}", file.display(), i + 1));
            }
        }
    }
    assert!(
        bad.is_empty(),
        "use preci_core::proc::command here, so GIT_DIR and friends do not leak:\n{}",
        bad.join("\n")
    );
}
