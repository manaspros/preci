//! Paths that a config names and preci writes, empties or deletes must stay in the repo.
//!
//! A `.preci.yml` can arrive with a pull, so the rules read the same on every system: `/` and `\`
//! both separate folders, `:` is a drive or a stream, and Windows' device names are refused.

use std::path::{Path, PathBuf};

use crate::config::{Config, ConfigError};
use crate::git::Repo;
use crate::proc::command;

/// Why `path`, counted from the folder `base` of the repo, can't be used, from its text alone.
/// `None` when it names something inside the repo.
pub fn why_outside(base: Option<&Path>, path: &Path) -> Option<&'static str> {
    let mut depth = 0usize;
    if let Some(base) = base
        && let Some(why) = walk(&base.to_string_lossy(), &mut depth)
    {
        return Some(why);
    }
    walk(&path.to_string_lossy(), &mut depth)
}

fn walk(text: &str, depth: &mut usize) -> Option<&'static str> {
    if text.starts_with(['/', '\\']) {
        return Some("is an absolute path");
    }
    if text.contains(':') {
        return Some("names a drive or a stream");
    }
    for part in text.split(['/', '\\']) {
        match part {
            "" | "." => {}
            ".." => match depth.checked_sub(1) {
                Some(less) => *depth = less,
                None => return Some("leads out of the repo"),
            },
            _ if part.ends_with(['.', ' ']) => {
                return Some("has a name that ends in a dot or a space");
            }
            _ if is_device(part) => return Some("names a device"),
            _ => *depth += 1,
        }
    }
    None
}

fn is_device(part: &str) -> bool {
    let stem = part.split('.').next().unwrap_or(part).trim_end();
    let stem = stem.to_ascii_uppercase();
    let numbered = |name: &str| {
        stem.strip_prefix(name)
            .is_some_and(|n| n.len() == 1 && n.as_bytes()[0].is_ascii_digit())
    };
    matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || numbered("COM")
        || numbered("LPT")
}

/// git's own folder, also under the short name Windows gives it.
fn is_git_dir(name: &str) -> bool {
    name.eq_ignore_ascii_case(".git") || name.eq_ignore_ascii_case("git~1")
}

/// Why a file at `path` can't be a report: [`why_outside`], and the repo itself or git's folder.
fn why_no_file(base: Option<&Path>, path: &Path) -> Option<&'static str> {
    let text = path.to_string_lossy();
    let parts = || text.split(['/', '\\']).filter(|p| !matches!(*p, "" | "."));
    why_outside(base, path).or_else(|| {
        if parts().next().is_none() {
            Some("names no file")
        } else if parts().any(is_git_dir) {
            Some("is inside git's own folder")
        } else {
            None
        }
    })
}

/// Where `path`, counted from the folder `base` of the repo at `root`, really is, with every link
/// and junction on the way followed. The error says why preci must not write there. Nothing that
/// doesn't exist yet counts against it.
pub fn resolve(root: &Path, base: Option<&Path>, path: &Path) -> Result<PathBuf, &'static str> {
    if let Some(why) = why_outside(base, path) {
        return Err(why);
    }
    const LINK: &str = "goes through a link that leaves the repo";
    let real = root
        .canonicalize()
        .map_err(|_| "can't be checked, because the repo's folder can't be read")?;
    let mut at = real.clone();
    let whole = [
        base.map(|b| b.to_string_lossy().into_owned()),
        Some(path.to_string_lossy().into_owned()),
    ];
    for part in whole.iter().flatten().flat_map(|t| t.split(['/', '\\'])) {
        match part {
            "" | "." => {}
            ".." => {
                at.pop();
            }
            name => {
                let next = at.join(name);
                at = match next.symlink_metadata() {
                    Ok(meta) => match next.canonicalize() {
                        Ok(there) => there,
                        Err(_) if meta.is_symlink() => return Err(LINK),
                        Err(_) => next,
                    },
                    Err(_) => next,
                };
            }
        }
        if !at.starts_with(&real) {
            return Err(LINK);
        }
    }
    Ok(at)
}

/// The file at `path`, counted from the folder `base` of `repo`, if preci may write, empty or
/// delete it: inside the repo, and not one that git tracks. The path that comes back is the one to
/// use, so that the file that is changed is the one that was checked.
pub fn scratch_file(
    repo: &Repo,
    base: Option<&Path>,
    path: &Path,
) -> Result<PathBuf, &'static str> {
    if let Some(why) = why_no_file(base, path) {
        return Err(why);
    }
    let target = resolve(&repo.root, base, path)?;
    let real = repo
        .root
        .canonicalize()
        .map_err(|_| "can't be checked, because the repo's folder can't be read")?;
    // The last part by its own name: deleting a link removes the link and not what it points at.
    let name = path.file_name().ok_or("names no file")?;
    let folder = match path.parent() {
        Some(parent) => resolve(&repo.root, base, parent)?,
        None => resolve(&repo.root, base, Path::new("."))?,
    };
    let named = folder.join(name);
    for file in [&named, &target] {
        let inside = file
            .strip_prefix(&real)
            .map_err(|_| "leads out of the repo")?;
        if inside.as_os_str().is_empty() {
            return Err("names no file");
        }
        if inside
            .components()
            .any(|c| is_git_dir(&c.as_os_str().to_string_lossy()))
        {
            return Err("is inside git's own folder");
        }
        if tracked(repo, &real, file)? {
            return Err("is a file that git tracks");
        }
    }
    Ok(named)
}

/// Whether the repo that holds `file` tracks it, or anything under it. A submodule is asked itself.
fn tracked(repo: &Repo, real: &Path, file: &Path) -> Result<bool, &'static str> {
    const UNKNOWN: &str = "can't be checked, because git doesn't say whether it tracks it";
    let submodule = file
        .ancestors()
        .skip(1)
        .take_while(|dir| *dir != real)
        .find(|dir| dir.join(".git").exists());
    let holder = submodule.unwrap_or(real);
    let inside = file.strip_prefix(holder).map_err(|_| UNKNOWN)?;
    let inside = inside.to_string_lossy().replace('\\', "/");
    // Where the file system doesn't tell `A` from `a`, neither may this.
    let magic = match cfg!(any(windows, target_os = "macos")) {
        true => ":(literal,icase)",
        false => ":(literal)",
    };
    let mut ask = match submodule {
        Some(dir) => {
            let mut git = command("git");
            git.arg("-C").arg(dir);
            git
        }
        None => repo.command(),
    };
    let out = ask
        .args(["ls-files", "-z", "--"])
        .arg(format!("{magic}{inside}"))
        .output()
        .map_err(|_| UNKNOWN)?;
    match out.status.success() {
        true => Ok(!out.stdout.is_empty()),
        false => Err(UNKNOWN),
    }
}

impl Config {
    /// Every path of this config that preci writes to, or has a tool write to, stays in the repo.
    /// What only the disk can tell, links and tracked files, is checked right before each write.
    pub fn check_paths(&self) -> Result<(), ConfigError> {
        for (name, def) in &self.checks {
            let cwd = def.cwd.as_deref();
            if let Some(cwd) = cwd
                && let Some(why) = why_outside(None, cwd)
            {
                return Err(ConfigError::plain(format!(
                    "check `{name}` has `cwd: {}`, which {why}; preci makes folders there. Write a folder of the repo, such as `cwd: web`",
                    cwd.display()
                )));
            }
            if let Some(report) = &def.report
                && let Some(why) = why_no_file(cwd, &report.path)
            {
                return Err(ConfigError::plain(format!(
                    "check `{name}` has `report.path: {}`, which {why}; preci deletes and writes that file. Write a path inside the repo, such as `path: .preci/out/{name}.xml`",
                    report.path.display()
                )));
            }
            if let Some(output) = def.eval.as_ref().and_then(|e| e.output.as_deref())
                && let Some(why) = why_outside(None, output)
            {
                return Err(ConfigError::plain(format!(
                    "check `{name}` has `eval.output: {}`, which {why}. Write a relative path, such as `output: results.json`",
                    output.display()
                )));
            }
        }
        Ok(())
    }
}
