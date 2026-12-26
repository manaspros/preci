//! The versions of the tools on this computer, to show them next to those that a job asks for.

use std::collections::{BTreeMap, BTreeSet};
use std::process::Stdio;
use std::time::{Duration, Instant};

use preci_core::git::Repo;
use preci_core::proc::{Held, command};

use crate::verify::clean_env::Env;

/// A program that takes longer is left out.
const LIMIT: Duration = Duration::from_secs(5);

/// What each of `programs` says that it is. One that isn't here, or says nothing, is left out. `env`:
/// all variables that it gets, when those are not the ones of this process.
pub(crate) fn of(
    repo: &Repo,
    programs: BTreeSet<&'static str>,
    env: Option<&Env>,
) -> BTreeMap<&'static str, String> {
    std::thread::scope(|scope| {
        let all: Vec<_> = programs
            .into_iter()
            .map(|program| (program, scope.spawn(move || version_of(repo, program, env))))
            .collect();
        all.into_iter()
            .filter_map(|(program, asked)| Some((program, asked.join().ok()??)))
            .collect()
    })
}

fn version_of(repo: &Repo, program: &str, env: Option<&Env>) -> Option<String> {
    let option = match program {
        "go" => "version",
        "java" => "-version",
        _ => "--version",
    };
    let names = match (env, cfg!(windows)) {
        (Some(env), _) => vec![crate::prep::program_in(&repo.root, program, env)?],
        // On Windows some of them are scripts.
        (None, true) => vec![program.to_string(), format!("{program}.cmd")],
        (None, false) => vec![program.to_string()],
    };
    let mut child = names.iter().find_map(|name| {
        let mut cmd = command(name);
        if let Some(env) = env {
            cmd.env_clear().envs(env);
        }
        cmd.arg(option)
            .current_dir(&repo.root)
            // To show a version is no reason to install one.
            .env("RUSTUP_AUTO_INSTALL", "0")
            .env("COREPACK_ENABLE_NETWORK", "0")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .held_spawn()
            .ok()
    })?;
    let started = Instant::now();
    while child.try_wait().ok()?.is_none() {
        if started.elapsed() > LIMIT {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let out = child.wait_with_output().ok()?;
    let said = [out.stdout, out.stderr].concat();
    version_in(&String::from_utf8_lossy(&said)).filter(|_| out.status.success())
}

/// The first word that looks like a version, such as `1.22.3` in `go version go1.22.3 linux/amd64`.
fn version_in(said: &str) -> Option<String> {
    said.split_whitespace().find_map(|word| {
        let word = word.trim_matches(|c: char| !c.is_ascii_alphanumeric());
        let word = word.trim_start_matches(|c: char| c.is_ascii_alphabetic());
        let number = word.starts_with(|c: char| c.is_ascii_digit()) && word.contains('.');
        number.then(|| word.to_string())
    })
}

#[cfg(test)]
mod tests {
    use super::version_in;

    #[test]
    fn the_version_is_found_in_what_a_program_says() {
        for (said, version) in [
            ("v22.1.0\n", "22.1.0"),
            ("Python 3.12.1", "3.12.1"),
            ("go version go1.22.3 linux/amd64", "1.22.3"),
            ("openjdk version \"21.0.2\" 2024-01-16", "21.0.2"),
            ("rustc 1.90.0 (1159e78c4 2025-09-14)", "1.90.0"),
        ] {
            assert_eq!(version_in(said).as_deref(), Some(version), "{said}");
        }
        assert_eq!(version_in("no such command"), None);
    }
}
