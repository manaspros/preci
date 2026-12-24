//! `preci run -- <command>`: any one command, protected like a check. It is no run of the checks:
//! nothing of it is in the index, the pass cache or a signoff.
//!
//! stdout belongs to the command. What preci has to say goes to stderr, and only when there is
//! something to say.

use std::path::{Path, PathBuf};

use preci_core::git::Repo;
use preci_core::report::Shortage;
use preci_discover::typed;
use preci_runner::Governed;
use preci_runner::command::{Command, Ending, run};

pub(super) fn run_command(words: Vec<String>) -> i32 {
    let dir = match std::env::current_dir() {
        Ok(dir) => dir,
        Err(e) => {
            eprintln!(
                "preci: the folder you are in can't be read ({e}). Go to another one, then run it again."
            );
            return 1;
        }
    };
    // Whatever is wrong with the repo, the command can run.
    let repo = super::open_repo().ok().flatten();
    let root = repo.as_ref().and_then(|r| root_above(&dir, &r.root));
    let root = root.unwrap_or_else(|| dir.clone());
    let kind = typed::known(&root, &dir, &words);
    let again = format!("preci run -- {}", line_of(&words));
    let command = Command {
        name: name_of(&words),
        repeatable: kind.is_some(),
        def: typed::definition(words, &dir, kind),
        root,
    };
    let by = governed(repo.as_ref(), &command.root, &dir);
    let tell = |line: String| eprintln!("preci: {line}.");
    match super::runtime().block_on(run(&command, &by, tell)) {
        Ending::Exited { code, hint } => {
            if let Some(hint) = hint {
                eprintln!(
                    "preci: {hint}. If the error above is about memory, run it again: {again}"
                );
            }
            code
        }
        Ending::NotStarted { code, why } => {
            eprintln!("preci: {why}. Correct that, then run: {again}");
            code
        }
        Ending::NoMemory { shortage, ran } => {
            eprint!("{}", no_memory(&command, &shortage, ran, &again));
            3
        }
        Ending::Abandoned => 1,
    }
}

/// Three lines: what happened, what used the memory, and what to do.
fn no_memory(command: &Command, shortage: &Shortage, ran: bool, again: &str) -> String {
    let name = &command.name;
    let what = match (ran, shortage.computer) {
        (false, _) => format!("`{name}` did not start. This is not a failure of the code"),
        (true, true) => format!("`{name}` has no result. This is not a failure of the code"),
        // It says so in `why`: far more than before.
        (true, false) => format!("`{name}` has no result"),
    };
    let most = match shortage.running.as_slice() {
        [] => String::new(),
        all if ran => format!(" Most of the memory was used by {}.", all.join(", ")),
        all => format!(" It waited for {}.", all.join(", ")),
    };
    let then = if !ran || command.repeatable {
        "Free some memory, then run"
    } else {
        "It was not run again, because it may have changed something. Look at that and free some memory, then run"
    };
    format!(
        "preci: not enough memory: {what}.\npreci: {}.{most}\npreci: {then}: {again}\n",
        upper_first(&shortage.why)
    )
}

fn upper_first(text: &str) -> String {
    let mut chars = text.chars();
    // `preci` stays as it is.
    match chars.next() {
        Some(first) if !text.starts_with("preci") => first.to_uppercase().chain(chars).collect(),
        _ => text.to_string(),
    }
}

/// `dir` is below `root`, in whatever way the two are written: the root in the form of `dir`.
fn root_above(dir: &Path, root: &Path) -> Option<PathBuf> {
    if dir.starts_with(root) {
        return Some(root.to_path_buf());
    }
    let root = root.canonicalize().ok()?;
    let same = |d: &&Path| d.canonicalize().is_ok_and(|d| d == root);
    dir.ancestors().find(same).map(Path::to_path_buf)
}

fn governed(repo: Option<&Repo>, root: &Path, dir: &Path) -> Governed {
    let mut by = match repo {
        Some(repo) => crate::machine::governed(repo, "command"),
        None => crate::machine::governed_in(dir, "command"),
    };
    // The same words in another folder are another command.
    if let Ok(below) = dir.strip_prefix(root) {
        by.scope.push_str(&format!("|{}", below.display()));
    }
    by
}

/// `cargo test` for all of its options. Others see it, so it must not hold more: an argument can be
/// a password.
fn name_of(words: &[String]) -> String {
    let program = words[0].rsplit(['/', '\\']).next().unwrap_or(&words[0]);
    let plain =
        |w: &&String| w.len() < 30 && w.chars().all(|c| c.is_ascii_alphabetic() || c == ':');
    match words.get(1).filter(plain) {
        Some(word) => format!("{program} {word}"),
        None => program.to_string(),
    }
}

/// The words as they can be typed again.
fn line_of(words: &[String]) -> String {
    let safe = |c: char| c.is_alphanumeric() || "-_./:=,+@%\\".contains(c);
    let quoted = words.iter().map(|word| {
        let backslash = !cfg!(windows) && word.contains('\\');
        if !word.is_empty() && word.chars().all(safe) && !backslash {
            word.clone()
        } else if word.contains('\'') {
            format!("\"{word}\"")
        } else {
            format!("'{word}'")
        }
    });
    quoted.collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_has_no_secrets_and_a_line_can_be_typed() {
        let words = |list: &[&str]| list.iter().map(|w| (*w).to_string()).collect::<Vec<_>>();
        assert_eq!(
            name_of(&words(&["/usr/bin/cargo", "test", "x"])),
            "cargo test"
        );
        assert_eq!(name_of(&words(&["tool", "--token=abc"])), "tool");
        assert_eq!(name_of(&words(&["tool"])), "tool");
        assert_eq!(
            line_of(&words(&["pytest", "-k", "a or b", "", "src/x.py"])),
            "pytest -k 'a or b' '' src/x.py"
        );
    }
}
