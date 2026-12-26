//! What this computer runs checks with.

use preci_core::proc::Held;
use preci_core::proc::{held_pipe_limit, read_beside};
use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::path::Path;
use std::process::Stdio;
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use indexmap::IndexMap;
use preci_core::config::{CheckDef, Where};
use preci_core::proc::command;

/// Each tool, and the commands that may know its version. The first that answers counts.
const TOOLS: [(&str, &[&[&str]]); 5] = [
    ("node", &[&["node", "--version"]]),
    ("python", PYTHON),
    ("go", &[&["go", "version"]]),
    ("rust", &[&["rustc", "--version"]]),
    // `--version` is newer than Java 8.
    ("java", &[&["java", "-version"]]),
];

#[cfg(windows)]
const PYTHON: &[&[&str]] = &[&["python", "--version"]];
#[cfg(not(windows))]
const PYTHON: &[&[&str]] = &[&["python", "--version"], &["python3", "--version"]];

/// How long a tool may take to say its version, and how long when it is asked once more. A computer
/// under load can need more than the first.
const LIMITS: [Duration; 2] = [Duration::from_secs(10), Duration::from_secs(60)];

use super::clean_env::Env;

/// Versions of node, python, go, rust and java. Missing tools are left out.
///
/// Version managers choose by folder, so this asks in `root`. A tool that gives no answer in time is
/// an error, not a missing tool: the versions are signed, and they choose the clean copy.
///
/// `env` are all variables that the tools get.
pub(super) fn detect_toolchain(root: &Path, env: &Env) -> Result<BTreeMap<String, String>> {
    detect(root, &super::plain_command(Vec::new()), Some(env))
}

/// The versions that each of `checks` gets, in its own folder and with its own variables. A check
/// that sets `PATH` has none: which program it finds then is up to what it starts.
///
/// `env` is the whole environment of the checks, when they do not get that of this process.
pub(super) fn toolchains<'a>(
    root: &Path,
    checks: &'a IndexMap<String, CheckDef>,
    env: Option<&Env>,
) -> Result<BTreeMap<&'a str, BTreeMap<String, String>>> {
    let mut asked: Vec<(&CheckDef, BTreeMap<String, String>)> = Vec::new();
    let mut found = BTreeMap::new();
    for (name, def) in checks {
        let sets_path = def.env.keys().any(|k| k.eq_ignore_ascii_case("PATH"));
        if def.r#where == Where::Remote || sets_path || !crate::prep::cwd_of(root, def).is_dir() {
            continue;
        }
        let same = |(other, _): &&(&CheckDef, _)| other.cwd == def.cwd && other.env == def.env;
        let versions = match asked.iter().find(same) {
            Some((_, versions)) => versions.clone(),
            None => {
                let versions = detect(root, def, env)?;
                asked.push((def, versions.clone()));
                versions
            }
        };
        found.insert(name.as_str(), versions);
    }
    Ok(found)
}

/// The versions in the folder of `like` and with its variables.
fn detect(root: &Path, like: &CheckDef, env: Option<&Env>) -> Result<BTreeMap<String, String>> {
    std::thread::scope(|s| {
        let asked: Vec<_> = TOOLS
            .iter()
            .map(|(name, ways)| {
                let asked = s.spawn(move || -> Result<Option<String>> {
                    for argv in *ways {
                        if let Some(version) = ask(root, like, argv, env, LIMITS)? {
                            return Ok(Some(version));
                        }
                    }
                    Ok(None)
                });
                (name.to_string(), asked)
            })
            .collect();
        let mut found = BTreeMap::new();
        for (name, asked) in asked {
            let version = asked
                .join()
                .unwrap_or_else(|panic| std::panic::resume_unwind(panic))?;
            found.extend(version.map(|version| (name, version)));
        }
        Ok(found)
    })
}

/// What `argv` says its version is. `None` when there is no such tool, or it tells none.
fn ask(
    root: &Path,
    like: &CheckDef,
    argv: &[&str],
    env: Option<&Env>,
    limits: [Duration; 2],
) -> Result<Option<String>> {
    if !is_real(argv[0], env) {
        return Ok(None);
    }
    for limit in limits {
        if let Answer::Says(version) = ask_once(root, like, argv, env, limit) {
            return Ok(version);
        }
    }
    let name = Path::new(argv[0]).file_stem().unwrap_or_default();
    bail!(
        "{0} did not say its version within {1} seconds, so preci can't tell what the checks would run with, and stopped. If this computer is busy, wait until it is not. If {0} always hangs, repair it. Then run `preci verify`.",
        name.to_string_lossy(),
        limits[1].as_secs()
    )
}

enum Answer {
    Says(Option<String>),
    /// This says nothing about whether the tool is there.
    TooSlow,
}

fn ask_once(
    root: &Path,
    like: &CheckDef,
    argv: &[&str],
    env: Option<&Env>,
    limit: Duration,
) -> Answer {
    let argv = argv.iter().map(|a| a.to_string()).collect();
    let def = CheckDef {
        cwd: like.cwd.clone(),
        env: like.env.clone(),
        ..super::plain_command(argv)
    };
    let prepared = crate::prep::prepare(root, &def, env);
    if prepared.not_started.is_some() {
        return Answer::Says(None);
    }
    let argv = prepared.def.run;
    let mut cmd = command(&argv[0]);
    if let Some(env) = env {
        // The files of the commit can decide what starts here, so it gets what the checks get.
        cmd.env_clear().envs(env);
    }
    let child = cmd
        .args(&argv[1..])
        .current_dir(crate::prep::cwd_of(root, &def))
        .envs(&def.env)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .held_spawn();
    let mut child = match child {
        Ok(child) => child,
        // Out of memory or processes.
        Err(e) if matches!(e.kind(), ErrorKind::OutOfMemory | ErrorKind::WouldBlock) => {
            std::thread::sleep(limit.min(Duration::from_secs(1)));
            return Answer::TooSlow;
        }
        Err(_) => return Answer::Says(None),
    };
    let out = read_beside(child.stdout.take());
    let err = read_beside(child.stderr.take());
    let give_up = Instant::now() + limit;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < give_up => std::thread::sleep(Duration::from_millis(5)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return Answer::TooSlow;
            }
        }
    };
    // Java writes to stderr. A program that the probe started may hold the pipes for long.
    let (Ok(Ok(mut said)), Ok(Ok(err))) = (
        out.recv_timeout(held_pipe_limit()),
        err.recv_timeout(held_pipe_limit()),
    ) else {
        return Answer::TooSlow;
    };
    said.extend(err);
    let version = version_in(&String::from_utf8_lossy(&said));
    Answer::Says(version.filter(|_| status.success()))
}

/// macOS has stand-ins for tools that aren't installed. Starting one opens a dialog that offers to
/// install it.
#[cfg(target_os = "macos")]
fn is_real(program: &str, env: Option<&Env>) -> bool {
    let path = match env {
        Some(env) => env.get(std::ffi::OsStr::new("PATH")).cloned(),
        None => std::env::var_os("PATH"),
    };
    let first = path.and_then(|path| {
        std::env::split_paths(&path)
            .map(|dir| dir.join(program))
            .find(|p| p.is_file())
    });
    if first.is_none_or(|p| p.parent() != Some(Path::new("/usr/bin"))) {
        return true;
    }
    let mut installed = match program {
        "java" => command("/usr/libexec/java_home"),
        _ => {
            let mut cmd = command("xcode-select");
            cmd.arg("-p");
            cmd
        }
    };
    installed
        .held_output(preci_core::proc::Input::Nothing)
        .is_ok_and(|o| o.status.success())
}

#[cfg(not(target_os = "macos"))]
fn is_real(_program: &str, _env: Option<&Env>) -> bool {
    true
}

/// The first version number in `text`: `22.4.0` for `v22.4.0`, `1.22.1` for `go version go1.22.1`,
/// `8.0_392` for Java's `"1.8.0_392"`.
fn version_in(text: &str) -> Option<String> {
    let found = text.split_whitespace().find_map(|word| {
        let word = word.trim_matches(['"', ',']);
        let word = word.strip_prefix("go").unwrap_or(word);
        let word = word.strip_prefix('v').unwrap_or(word);
        word.starts_with(|c: char| c.is_ascii_digit())
            .then_some(word)
    })?;
    let old_java = text.contains("version \"1.");
    let found = found
        .strip_prefix("1.")
        .filter(|_| old_java)
        .unwrap_or(found);
    Some(found.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The fake tool needs `ms` for its answer, and may take `limits`.
    fn slow(ms: &str, limits: [u64; 2]) -> Result<Option<String>> {
        let tool = preci_testkit::fake_tool_path();
        let tool = tool.to_str().unwrap();
        let like = crate::verify::plain_command(Vec::new());
        let argv = [tool, "--stdout-lines", "1", "--sleep-ms", ms];
        let limits = limits.map(Duration::from_millis);
        ask(&std::env::temp_dir(), &like, &argv, None, limits)
    }

    #[test]
    fn a_slow_tool_is_not_a_missing_one() {
        let quick = slow("0", [60_000, 60_000]).unwrap();
        assert!(quick.is_some());
        assert_eq!(slow("1500", [100, 60_000]).unwrap(), quick);
        let e = slow("60000", [100, 1000]).unwrap_err().to_string();
        assert!(
            e.contains("did not say its version within 1 seconds"),
            "{e}"
        );
        assert!(e.ends_with("run `preci verify`."), "{e}");

        let like = crate::verify::plain_command(Vec::new());
        let limits = [Duration::ZERO; 2];
        let missing = ask(
            &std::env::temp_dir(),
            &like,
            &["no-such-tool-1"],
            None,
            limits,
        );
        assert_eq!(missing.unwrap(), None);
    }

    #[test]
    fn versions_as_the_tools_print_them() {
        for (said, version) in [
            ("v22.4.0\n", "22.4.0"),
            ("Python 3.13.1", "3.13.1"),
            ("go version go1.22.1 linux/amd64", "1.22.1"),
            ("rustc 1.89.0 (29483883e 2025-08-04)", "1.89.0"),
            ("openjdk version \"17.0.9\" 2023-10-17", "17.0.9"),
            (
                "Picked up JAVA_TOOL_OPTIONS: -Xmx1g\njava version \"1.8.0_392\"",
                "8.0_392",
            ),
        ] {
            assert_eq!(version_in(said).as_deref(), Some(version), "{said}");
        }
        assert_eq!(version_in("command not found"), None);
    }
}

#[cfg(test)]
mod held_pipe_tests {
    use super::*;

    #[test]
    fn a_program_that_holds_the_pipe_of_an_ended_probe_is_not_waited_for() {
        let dir = tempfile::tempdir().unwrap();
        let like = super::super::plain_command(Vec::new());
        let argv = ["git", "-c", "alias.x=!sleep 40 & echo 1.2.3", "x"];
        let started = Instant::now();
        let limit = Duration::from_secs(20);
        ask_once(dir.path(), &like, &argv, None, limit);
        assert!(started.elapsed() < Duration::from_secs(30));
    }
}
