//! Where the files that preci reads, writes or deletes may be.
//!
//! A `.preci.yml` can arrive with a pull. preci never changes a file at a path that it names: it
//! only reads one, inside the repo and outside git's folders. The files that preci names itself,
//! below `.preci/`, it also writes and deletes, unless git tracks them.

use crate::proc::{Held, Input};
use std::path::{Path, PathBuf};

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
    // Elsewhere these are ordinary names.
    if cfg!(windows) && text.contains(':') {
        return Some("names a drive or a stream");
    }
    for part in text.split(['/', '\\']) {
        match part {
            "" | "." => {}
            ".." => match depth.checked_sub(1) {
                Some(less) => *depth = less,
                None => return Some("leads out of the repo"),
            },
            _ if cfg!(windows) && part.ends_with(['.', ' ']) => {
                return Some("has a name that ends in a dot or a space");
            }
            _ if cfg!(windows) && is_device(part) => return Some("names a device"),
            _ => *depth += 1,
        }
    }
    None
}

fn is_device(part: &str) -> bool {
    let stem = part.split('.').next().unwrap_or(part).trim_end();
    let stem = stem.to_ascii_uppercase();
    // Windows takes `COM¹` for a device as well.
    let digit = |c: char| c.is_ascii_digit() || matches!(c, '¹' | '²' | '³');
    let numbered = |name: &str| {
        stem.strip_prefix(name).is_some_and(|n| {
            let mut n = n.chars();
            n.next().is_some_and(digit) && n.next().is_none()
        })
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
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => next,
                    Err(_) => return Err("can't be looked at"),
                };
            }
        }
        if !at.starts_with(&real) {
            return Err(LINK);
        }
    }
    Ok(at)
}

/// Where `path`, counted from the folder `base` of `repo`, really is, if that is inside the repo and
/// in no git folder. preci may read a file there.
pub fn readable(repo: &Repo, base: Option<&Path>, path: &Path) -> Result<PathBuf, &'static str> {
    if let Some(why) = why_no_file(base, path) {
        return Err(why);
    }
    let target = resolve(&repo.root, base, path)?;
    let real = real_root(repo)?;
    outside_git(&git_folders(repo)?, &real, &target)?;
    Ok(target)
}

fn real_root(repo: &Repo) -> Result<PathBuf, &'static str> {
    repo.root
        .canonicalize()
        .map_err(|_| "can't be checked, because the repo's folder can't be read")
}

/// `file` is below the repo's folder `real`, and no folder of git's is on the way to it.
fn outside_git(git_folders: &[PathBuf], real: &Path, file: &Path) -> Result<(), &'static str> {
    let inside = file
        .strip_prefix(real)
        .map_err(|_| "leads out of the repo")?;
    if inside.as_os_str().is_empty() {
        return Err("names no file");
    }
    let by_name = inside
        .components()
        .any(|c| is_git_dir(&c.as_os_str().to_string_lossy()));
    // A bare clone or the git folder of a repo inside this one can have any name.
    let mut below = file.ancestors().take_while(|dir| *dir != real);
    let looks = |dir: &Path| {
        dir.join("HEAD").is_file() && dir.join("objects").is_dir() && dir.join("refs").is_dir()
    };
    if by_name || below.any(looks) || git_folders.iter().any(|dir| file.starts_with(dir)) {
        return Err("is inside git's own folder");
    }
    Ok(())
}

/// The file at `path`, counted from the folder `base` of `repo`, if preci may write, empty or
/// delete it, as for one that it names itself: inside the repo, and not one that git tracks. The path that comes back is the one to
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
    let real = real_root(repo)?;
    // The last part by its own name: deleting a link removes the link and not what it points at.
    let name = path.file_name().ok_or("names no file")?;
    let folder = match path.parent() {
        Some(parent) => resolve(&repo.root, base, parent)?,
        None => resolve(&repo.root, base, Path::new("."))?,
    };
    let named = folder.join(name);
    let git_folders = git_folders(repo)?;
    for file in [&named, &target] {
        outside_git(&git_folders, &real, file)?;
        own_to_change(repo, &real, file)?;
    }
    Ok(named)
}

/// Where this repo keeps what git knows of it, wherever that is and whatever it is called.
fn git_folders(repo: &Repo) -> Result<[PathBuf; 2], &'static str> {
    let out = repo
        .command()
        .args(["rev-parse", "--absolute-git-dir"])
        .held_output(Input::Nothing);
    let out = out.ok().filter(|out| out.status.success()).ok_or(UNKNOWN)?;
    let own = String::from_utf8_lossy(&out.stdout);
    let real = |dir: &Path| dir.canonicalize().map_err(|_| UNKNOWN);
    Ok([real(Path::new(own.trim()))?, real(&repo.common_dir)?])
}

const UNKNOWN: &str = "can't be checked, because git doesn't answer";

/// Whether git says that `file` is not one of its own: the list of the repo that holds it doesn't
/// have the name, and a file that exists is named among the untracked ones. A submodule is asked
/// itself.
fn own_to_change(repo: &Repo, real: &Path, file: &Path) -> Result<(), &'static str> {
    let submodule = file
        .ancestors()
        .skip(1)
        .take_while(|dir| *dir != real)
        .find(|dir| dir.join(".git").exists());
    let holder = submodule.unwrap_or(real);
    let inside = file.strip_prefix(holder).map_err(|_| UNKNOWN)?;
    // Where the file system doesn't tell `A` from `a`, neither may this.
    let folded = cfg!(any(windows, target_os = "macos"));
    let fold = |name: &str| match folded {
        true => name.to_lowercase(),
        false => name.to_string(),
    };
    let inside = fold(&inside.to_string_lossy().replace('\\', "/"));
    let list = |args: &[&str]| {
        let mut ask = match submodule {
            Some(dir) => {
                let mut git = command("git");
                git.arg("-C").arg(dir);
                git
            }
            None => repo.command(),
        };
        let out = ask
            .args(["ls-files", "-z"])
            .args(args)
            .held_output(Input::Nothing);
        let out = out.ok().filter(|out| out.status.success()).ok_or(UNKNOWN)?;
        let names = String::from_utf8_lossy(&out.stdout);
        let names = names.split('\0').filter(|n| !n.is_empty());
        Ok::<Vec<String>, &str>(names.map(fold).collect())
    };
    let under = format!("{inside}/");
    let is_it = |name: &String| *name == inside || name.starts_with(&under);
    if list(&[])?.iter().any(is_it) {
        return Err("is a file that git tracks");
    }
    match file.symlink_metadata() {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(_) => Err("can't be looked at"),
        // git has to name it: that no list has it may also mean that the list is wrong.
        Ok(_) => {
            let magic = match folded {
                true => ":(literal,icase)",
                false => ":(literal)",
            };
            let spec = format!("{magic}{inside}");
            let others = list(&["--others", "--", &spec])?;
            let named = others.contains(&inside);
            named.then_some(()).ok_or(UNKNOWN)
        }
    }
}
