//! Keeps the folders of the person's own checkouts out of a run on a clean copy.
//!
//! Many shells put `node_modules/.bin` or a `.venv` of the working copy into the PATH. A check on the
//! clean copy would find its programs there, and pass with packages that no commit installs. So
//! nothing in any worktree of the repo reaches a check or `setup` through a variable.

use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, bail};
use preci_core::git::Repo;
use preci_core::proc::{Held, Input};
use preci_core::report::NotStarted;

use super::clean_env::Env;

/// Who is logged in and where temporary files go. Without these many programs don't start.
const STAY: [&str; 8] = [
    "HOME",
    "USERPROFILE",
    "HOMEPATH",
    "APPDATA",
    "LOCALAPPDATA",
    "TEMP",
    "TMP",
    "TMPDIR",
];

/// Settings of git, not places of programs. git doesn't start when one of the counted ones is missing.
const GIT_SETTINGS: &str = "GIT_CONFIG_";

/// The worktrees of a repo, the working copy among them.
pub(crate) struct OwnFolders {
    /// Each as git writes it and as it really is, in the form of [`folded`].
    all: Vec<PathBuf>,
}

/// Entries of the PATH that a clean run leaves out, each with what to call it.
#[derive(Debug, Clone, Default)]
pub(crate) struct LeftOut(BTreeMap<PathBuf, String>);

impl OwnFolders {
    /// Those of all these repos together.
    pub fn of_all(repos: &[Option<&Repo>]) -> Result<OwnFolders> {
        let mut folders = Vec::new();
        for repo in repos.iter().flatten() {
            folders.extend(worktrees(repo)?);
        }
        Ok(OwnFolders::new(folders.into_iter()))
    }

    pub(super) fn new(folders: impl Iterator<Item = PathBuf>) -> OwnFolders {
        let mut all: Vec<PathBuf> = folders
            .flat_map(|dir| [folded(&without_dots(&dir)), folded(&resolved(&dir))])
            .collect();
        all.sort();
        all.dedup();
        OwnFolders { all }
    }

    /// The part of `path` below the worktree that it is in.
    fn below(&self, path: &Path) -> Option<String> {
        // A link in the working copy counts, and so does one that leads into it.
        let forms = [without_dots(path), resolved(path)];
        forms.iter().find_map(|path| {
            let folded = folded(path);
            let of = |dir: &&PathBuf| folded.starts_with(dir);
            let depth = self.all.iter().find(of)?.components().count();
            let rest: PathBuf = path.components().skip(depth).collect();
            Some(rest.to_string_lossy().replace('\\', "/"))
        })
    }

    /// Take everything in these folders out of the values of `env`. A relative entry of the PATH goes
    /// too: it means another folder for each program that reads it.
    pub fn take_out(&self, env: &mut Env, left_out: &mut LeftOut) {
        let mut empty = Vec::new();
        for (name, value) in env.iter_mut() {
            let upper = name.to_string_lossy().to_ascii_uppercase();
            if STAY.contains(&upper.as_str()) || upper.starts_with(GIT_SETTINGS) {
                continue;
            }
            let is_path = upper == "PATH";
            let mut stay = Vec::new();
            let mut gone = false;
            for entry in std::env::split_paths(value) {
                let relative = !entry.is_absolute();
                let below = match relative {
                    true => is_path.then(|| entry.to_string_lossy().replace('\\', "/")),
                    false => self.below(&entry),
                };
                match below {
                    Some(called) => {
                        gone = true;
                        if is_path && !entry.as_os_str().is_empty() {
                            left_out.0.insert(entry, called);
                        }
                    }
                    None => stay.push(entry),
                }
            }
            if !gone {
                continue;
            }
            *value = std::env::join_paths(&stay).unwrap_or_default();
            // On Windows a program without a PATH is looked for in the one of preci.
            if stay.is_empty() && !(is_path && cfg!(windows)) {
                empty.push(name.clone());
            }
        }
        for name in empty {
            env.remove(&name);
        }
    }
}

impl LeftOut {
    /// Why `program` was not found, when one of these folders has it.
    pub fn explain(&self, program: &str) -> Option<NotStarted> {
        if program.contains(['/', '\\']) {
            return None;
        }
        let ends: &[&str] = match cfg!(windows) {
            true => &["", ".exe", ".cmd", ".bat", ".com"],
            false => &[""],
        };
        let has = |dir: &Path| {
            ends.iter()
                .any(|end| dir.join(format!("{program}{end}")).is_file())
        };
        let (_, called) = self.0.iter().find(|(dir, _)| has(dir))?;
        let called = called.trim_end_matches('/');
        Some(NotStarted {
            program: program.to_string(),
            reason: format!(
                "`{program}` is only in `{called}` of your working copy, and a clean run leaves that out of the PATH"
            ),
            fix: format!(
                "Install it with `setup` in .preci.yml, and write where it is then in the check, such as `{called}/{program}`"
            ),
        })
    }
}

fn worktrees(repo: &Repo) -> Result<Vec<PathBuf>> {
    let out = repo
        .command()
        .args(["worktree", "list", "--porcelain"])
        .held_output(Input::Nothing)
        .context("could not start git")?;
    if !out.status.success() {
        bail!(
            "git could not list the worktrees of this repo: {}. Run `git worktree list` to see why",
            preci_core::git::said(&String::from_utf8_lossy(&out.stderr))
        );
    }
    let listed = String::from_utf8_lossy(&out.stdout);
    let listed = listed.lines().filter_map(|l| l.strip_prefix("worktree "));
    Ok(listed
        .map(PathBuf::from)
        .chain([repo.root.clone()])
        .collect())
}

/// `path` without links and short names. What doesn't exist keeps its name below the last folder that
/// does.
fn resolved(path: &Path) -> PathBuf {
    let path = without_dots(path);
    let mut rest = Vec::new();
    let mut at = path.as_path();
    loop {
        if let Ok(real) = at.canonicalize() {
            return rest.iter().rev().fold(real, |dir, name| dir.join(name));
        }
        let (Some(dir), Some(name)) = (at.parent(), at.file_name()) else {
            return path;
        };
        rest.push(name.to_os_string());
        at = dir;
    }
}

/// `/a/c` for `/a/./b/../c`.
fn without_dots(path: &Path) -> PathBuf {
    let mut plain = PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                plain.pop();
            }
            other => plain.push(other),
        }
    }
    plain
}

/// A form in which two names of one folder are the same. The number of its parts stays, apart from
/// what Windows writes before the drive.
fn folded(path: &Path) -> PathBuf {
    if !cfg!(any(windows, target_os = "macos")) {
        return path.to_path_buf();
    }
    let text = path.to_string_lossy().to_lowercase();
    let text = match text.strip_prefix(r"\\?\unc\") {
        Some(share) => format!(r"\\{share}"),
        None => text.strip_prefix(r"\\?\").unwrap_or(&text).to_string(),
    };
    PathBuf::from(text)
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;

    use super::*;

    fn joined(paths: &[&Path]) -> OsString {
        std::env::join_paths(paths).unwrap()
    }

    fn cleaned(own: &Path, given: &[(&str, OsString)]) -> (Env, LeftOut) {
        let mut env: Env = given
            .iter()
            .map(|(name, value)| ((*name).into(), value.clone()))
            .collect();
        let mut left = LeftOut::default();
        OwnFolders::new([own.to_path_buf()].into_iter()).take_out(&mut env, &mut left);
        (env, left)
    }

    fn get<'a>(env: &'a Env, name: &str) -> Option<&'a OsString> {
        env.get(std::ffi::OsStr::new(name))
    }

    #[test]
    fn nothing_leads_into_the_working_copy() {
        let tmp = tempfile::tempdir().unwrap();
        let (own, other) = (tmp.path().join("repo"), tmp.path().join("repo-tools"));
        for dir in [&own.join(".venv/bin"), &other] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let gone = own.join("node_modules/.bin");
        let dotted = other.join("../repo/bin");
        let (env, _) = cleaned(
            &own,
            &[
                (
                    "PATH",
                    joined(&[
                        &gone,
                        &other,
                        &own.join(".venv/bin"),
                        &dotted,
                        Path::new("bin"),
                    ]),
                ),
                ("VIRTUAL_ENV", own.join(".venv").into()),
                ("NODE_PATH", joined(&[&own.join("lib"), &other])),
                ("CARGO_TARGET_DIR", other.clone().into()),
                ("HOME", own.clone().into()),
                ("LANG", "C.UTF-8".into()),
                ("HTTPS_PROXY", "http://proxy.acme.dev:3128/x".into()),
            ],
        );
        assert_eq!(get(&env, "PATH"), Some(&joined(&[&other])));
        assert_eq!(get(&env, "VIRTUAL_ENV"), None);
        assert_eq!(get(&env, "NODE_PATH"), Some(&joined(&[&other])));
        assert_eq!(get(&env, "CARGO_TARGET_DIR"), Some(&other.into()));
        assert_eq!(get(&env, "HOME"), Some(&own.into()));
        assert_eq!(get(&env, "LANG"), Some(&"C.UTF-8".into()));
        let proxy = "http://proxy.acme.dev:3128/x".into();
        assert_eq!(get(&env, "HTTPS_PROXY"), Some(&proxy));
    }

    #[test]
    fn a_program_that_is_only_there_is_explained() {
        let tmp = tempfile::tempdir().unwrap();
        let own = tmp.path().join("repo");
        let bin = own.join("node_modules/.bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(bin.join("mytool"), "").unwrap();
        let (_, left) = cleaned(&own, &[("PATH", bin.into())]);
        let why = left.explain("mytool").unwrap();
        assert!(why.reason.contains("`node_modules/.bin`"), "{why:?}");
        assert_eq!(left.explain("other"), None);
    }

    #[cfg(windows)]
    #[test]
    fn case_does_not_hide_a_folder_on_windows() {
        let tmp = tempfile::tempdir().unwrap();
        let own = tmp.path().join("Repo");
        std::fs::create_dir_all(own.join("bin")).unwrap();
        let shouted = own.join("bin").to_string_lossy().to_uppercase();
        let (env, left) = cleaned(&own, &[("Path", shouted.into())]);
        // Not gone: a program without one gets that of preci.
        assert_eq!(get(&env, "Path"), Some(&OsString::new()));
        assert_eq!(left.0.values().next().map(String::as_str), Some("BIN"));
    }

    #[cfg(unix)]
    #[test]
    fn a_link_into_the_working_copy_is_seen() {
        let tmp = tempfile::tempdir().unwrap();
        let own = tmp.path().join("repo");
        std::fs::create_dir_all(own.join("bin")).unwrap();
        let link = tmp.path().join("link");
        std::os::unix::fs::symlink(&own, &link).unwrap();
        let (env, _) = cleaned(&own, &[("PATH", link.join("bin").into())]);
        assert_eq!(get(&env, "PATH"), None);
        // And the other way round: the repo is known by the link.
        let (env, _) = cleaned(&link, &[("PATH", own.join("bin").into())]);
        assert_eq!(get(&env, "PATH"), None);
    }
}
