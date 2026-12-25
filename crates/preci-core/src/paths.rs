//! Where preci keeps its state (`<git-common-dir>/preci/`), and where the files a check names are.
//!
//! Using the common dir means every worktree of a repo shares one state directory.

use std::path::{Path, PathBuf};

use crate::git::Repo;

/// `path` for a person to read. git writes `/` on Windows, too, and what is joined to that gets
/// `\\`, so one path would show both.
pub fn shown(path: &Path) -> String {
    let text = path.display().to_string();
    if cfg!(windows) {
        text.replace('/', "\\")
    } else {
        text
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreciPaths {
    pub state: PathBuf,
    pub runs: PathBuf,
    pub index_db: PathBuf,
    pub cache: PathBuf,
}

impl PreciPaths {
    pub fn for_repo(repo: &Repo) -> PreciPaths {
        let state = repo.common_dir.join("preci");
        PreciPaths {
            runs: state.join("runs"),
            index_db: state.join("index.db"),
            cache: state.join("cache"),
            state,
        }
    }
}

/// The folder a check runs in, for turning the paths its tool prints into repo paths and back.
pub struct CheckDir<'a> {
    root: &'a Path,
    dir: PathBuf,
    /// `dir` seen from the root (`packages/a`, empty for the root itself). `None` outside the repo.
    rel: Option<String>,
}

/// A file a tool named.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Located {
    /// For people and agents: relative to the repo root with `/`, or as printed when the file is
    /// not in the repo.
    pub shown: String,
    /// For fingerprints: the same in every checkout of the repo, whichever files exist there.
    pub stable: String,
}

impl<'a> CheckDir<'a> {
    pub fn new(root: &'a Path, cwd: Option<&Path>) -> CheckDir<'a> {
        let (dir, rel) = match cwd {
            None => (root.to_path_buf(), Some(String::new())),
            Some(c) => {
                let dir = root.join(c);
                let rel = strip_root(&dir.to_string_lossy(), root).and_then(|r| tidy(&r));
                (dir, rel)
            }
        };
        CheckDir { root, dir, rel }
    }

    /// Find `file`, as the check's tool printed it. `home` is the checkout that `root` was made
    /// from: links in a temporary worktree (`node_modules`) lead back to it.
    pub fn locate(&self, file: &str, home: &Path) -> Located {
        if is_absolute(file) {
            let found = strip_root(file, self.root).or_else(|| strip_root(file, home));
            return match found.and_then(|f| tidy(&f)) {
                Some(shown) => Located {
                    stable: self.below(&shown).unwrap_or(&shown).to_string(),
                    shown,
                },
                None => Located {
                    shown: file.to_string(),
                    stable: file.to_string(),
                },
            };
        }
        // The generic log parser leaves Windows separators in place.
        let slashes = file.replace('\\', "/");
        // Without `..` before the look: Linux and macOS find nothing at `dist/../src/x.ts` while
        // `dist` is missing, and Windows does.
        let in_repo = |path: &str| tidy(path).filter(|p| self.root.join(p).exists());
        let shown = match self.rel.as_deref() {
            Some(rel) => in_repo(&format!("{rel}/{slashes}")).or_else(|| in_repo(&slashes)),
            None if self.dir.join(&slashes).exists() => None,
            None => in_repo(&slashes),
        };
        Located {
            shown: shown.unwrap_or_else(|| file.to_string()),
            stable: file.to_string(),
        }
    }

    /// The opposite of [`CheckDir::locate`]: a shown file as the tool, started in this folder,
    /// has to be given it.
    pub fn for_tool(&self, shown: &str) -> String {
        if let Some(rest) = self.below(shown) {
            return rest.to_string();
        }
        let Some(rel) = self.rel.as_deref() else {
            return shown.to_string();
        };
        if is_absolute(shown) || !self.root.join(shown).exists() {
            return shown.to_string();
        }
        // The shortest way there: test tools compare it with their own form of the path.
        let (from, to): (Vec<&str>, Vec<&str>) =
            (rel.split('/').collect(), shown.split('/').collect());
        let common = from.iter().zip(&to).take_while(|(a, b)| a == b).count();
        let mut parts = vec![".."; from.len() - common];
        parts.extend(&to[common..]);
        parts.join("/")
    }

    /// `path` (relative to the root) seen from this folder, when it is in it.
    fn below<'p>(&self, path: &'p str) -> Option<&'p str> {
        match self.rel.as_deref()? {
            "" => Some(path),
            rel => path.strip_prefix(rel)?.strip_prefix('/'),
        }
    }
}

/// Whether a file says on its first line which program reads it: `#!/bin/sh`.
pub fn is_script(file: &Path) -> bool {
    use std::io::Read;
    let mut start = [0; 2];
    std::fs::File::open(file).is_ok_and(|mut f| f.read_exact(&mut start).is_ok()) && start == *b"#!"
}

/// `path` relative to `root`, with `/`, when it is an absolute path in it. Slashes, the `\\?\`
/// prefix, the case of letters, and links on the way to either do not matter.
pub fn strip_root(path: &str, root: &Path) -> Option<String> {
    if let Some(rest) = strip_root_as_written(path, root) {
        return Some(rest);
    }
    let path = slashed(path);
    if !is_absolute(&path) {
        return None;
    }
    // Looking at a network path could contact any server a log names.
    if path.starts_with("//") {
        return None;
    }
    let real = |p: &Path| Some(slashed(&p.canonicalize().ok()?.to_string_lossy()));
    let root = real(root)?;
    below(&path, &root).or_else(|| below(&real(Path::new(&path))?, &root))
}

/// [`strip_root`] without a look at the disk, so it doesn't see through links.
pub fn strip_root_as_written(path: &str, root: &Path) -> Option<String> {
    if !is_absolute(path) {
        return None;
    }
    let path = slashed(path);
    let root = is_absolute(&path).then(|| slashed(&root.to_string_lossy()))?;
    below(&path, &root)
}

fn below(path: &str, root: &str) -> Option<String> {
    let root = root.trim_end_matches('/');
    let head = path.get(..root.len())?;
    let rest = path[root.len()..].strip_prefix('/')?;
    head.eq_ignore_ascii_case(root).then(|| rest.to_string())
}

/// `/` separators and no `\\?\` prefix.
fn slashed(path: &str) -> String {
    let path = path.replace('\\', "/");
    match path.strip_prefix("//?/") {
        Some(rest) => match rest.strip_prefix("UNC/") {
            Some(share) => format!("//{share}"),
            None => rest.to_string(),
        },
        None => path,
    }
}

fn is_absolute(path: &str) -> bool {
    let b = path.as_bytes();
    path.starts_with(['/', '\\'])
        || (b.len() > 2
            && b[0].is_ascii_alphabetic()
            && b[1] == b':'
            && matches!(b[2], b'/' | b'\\'))
}

/// Resolve `.` and `..` in a relative path. `None` when it leaves the folder it starts from.
fn tidy(path: &str) -> Option<String> {
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            p => parts.push(p),
        }
    }
    Some(parts.join("/"))
}
