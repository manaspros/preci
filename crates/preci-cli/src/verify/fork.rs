//! Where the current commit left the default branch, asked of the remote itself.

use preci_core::proc::{Held, Input};
use std::time::Duration;

use preci_core::git::{Repo, is_object_id};

use crate::cmd::signoff::ask_remote;
use crate::resolve::no_common_commit;

const ASK_TIMEOUT: Duration = Duration::from_secs(20);
const FETCH_TIMEOUT: Duration = Duration::from_secs(120);

/// The newest commit of the remote's default branch, asked of the remote. The commit is fetched if
/// it isn't here yet, and no ref of the user moves. The error says what to do.
pub(crate) fn fetch_tip(repo: &Repo) -> Result<String, String> {
    let known = crate::main_branch::known(repo)
        .map_err(|e| format!("{}. Run `preci doctor`.", e.in_short()))?;
    let default = known.branch.unwrap_or_default();
    let (remote, _) = default
        .split_once('/')
        .ok_or("this repo has no default branch from a remote. Get it with `git fetch`.")?;
    let unreadable = || {
        format!(
            "the default branch could not be read from `{remote}`, so the test guard can't tell which changes are yours. Check your network, then run `preci verify`."
        )
    };
    let said = ask_remote(
        repo,
        &["ls-remote", "--symref", remote, "HEAD"],
        ASK_TIMEOUT,
    )
    .ok_or_else(unreadable)?;
    let Some((branch, tip)) = tip_in(repo, &said) else {
        return Err(format!(
            "`{remote}` has no default branch with a commit. Look at it with `git remote show {remote}`."
        ));
    };
    if !has_commit(repo, tip) {
        let only = only_theirs(remote);
        ask_remote(
            repo,
            &fetch_of(&only, remote, &nowhere(branch)),
            FETCH_TIMEOUT,
        )
        .filter(|_| has_commit(repo, tip))
        .ok_or_else(unreadable)?;
    }
    Ok(tip.to_string())
}

/// The default branch by its full name and its newest commit, from what
/// `ls-remote --symref <remote> HEAD` prints. `None` when the remote has none.
pub(crate) fn tip_in<'a>(repo: &Repo, said: &'a str) -> Option<(&'a str, &'a str)> {
    let (mut branch, mut tip) = (None, None);
    for line in said.lines() {
        if let Some((left, "HEAD")) = line.split_once('\t') {
            match left.strip_prefix("ref: ") {
                Some(name) => branch = Some(name),
                None => tip = Some(left),
            }
        }
    }
    // The server chose both: see [`Repo::is_branch_ref`].
    let branch = branch.filter(|name| repo.is_branch_ref(name));
    let tip = tip.filter(|id| is_object_id(id));
    Some((branch?, tip?))
}

/// The commits that git may tell `remote` it has: only those that `remote` gave this clone. Without
/// this git also names commits that were never pushed.
pub(crate) fn only_theirs(remote: &str) -> String {
    format!("--negotiation-tip=refs/remotes/{remote}/*")
}

/// Gets the commits of `spec`, which [`nowhere`] made, and moves no ref of the user, `FETCH_HEAD`
/// included.
pub(crate) fn fetch_of<'a>(only: &'a str, remote: &'a str, spec: &'a str) -> [&'a str; 10] {
    [
        "fetch",
        "--quiet",
        "--no-tags",
        "--no-write-fetch-head",
        "--no-recurse-submodules",
        "--refmap=",
        only,
        "--end-of-options",
        remote,
        spec,
    ]
}

/// The refspec of `branch` with nothing after the colon: the fetch writes no ref.
pub(crate) fn nowhere(branch: &str) -> String {
    format!("{branch}:")
}

/// The merge base of `HEAD` and `tip`, which is from [`fetch_tip`]. The error says what to do.
pub(super) fn point(repo: &Repo, tip: &str) -> Result<String, String> {
    if let Some(base) = repo.merge_base(tip).map_err(|e| e.to_string())? {
        return Ok(base);
    }
    Err(if is_shallow(repo) {
        "this clone doesn't have enough history to tell where your branch left the default branch, so preci can't tell which changes are yours, or whether the branch has to be updated. Get it with `git fetch --unshallow`, then run `preci verify`.".into()
    } else {
        no_common_commit(&repo.default_branch().ok().flatten().unwrap_or_default())
    })
}

pub(crate) fn has_commit(repo: &Repo, id: &str) -> bool {
    let spec = format!("{id}^{{commit}}");
    // Offline: in a clone without all files, git would otherwise fetch a missing commit by itself,
    // for as long as it takes.
    let mut ask = repo.offline().command();
    let out = ask
        .args(["cat-file", "-e", &spec])
        .held_output(Input::Nothing);
    out.is_ok_and(|o| o.status.success())
}

pub(crate) fn is_shallow(repo: &Repo) -> bool {
    let mut ask = repo.command();
    let out = ask
        .args(["rev-parse", "--is-shallow-repository"])
        .held_output(Input::Nothing);
    out.is_ok_and(|o| o.stdout.starts_with(b"true"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use preci_testkit::{fake_tool_path, sandboxed};
    use std::path::Path;

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = sandboxed("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}");
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    }

    /// The name of the default branch is the server's to choose, and it becomes part of a fetch.
    #[test]
    fn a_branch_name_from_the_server_that_names_a_local_ref_is_not_fetched() {
        let tmp = tempfile::tempdir().unwrap();
        let (bare, work) = (tmp.path().join("remote.git"), tmp.path().join("work"));
        for dir in [&bare, &work] {
            std::fs::create_dir(dir).unwrap();
        }
        git(&bare, &["init", "-q", "--bare", "-b", "main"]);
        git(&work, &["init", "-q", "-b", "main"]);
        git(&work, &["commit", "-q", "--allow-empty", "-m", "base"]);
        let address = bare.display().to_string().replace('\\', "/");
        git(&work, &["remote", "add", "origin", &address]);
        git(&work, &["push", "-q", "origin", "main"]);
        git(&work, &["branch", "victim"]);
        git(&work, &["commit", "-q", "--allow-empty", "-m", "theirs"]);
        git(&work, &["push", "-q", "origin", "HEAD:refs/heads/q"]);
        git(&work, &["reset", "-q", "--hard", "HEAD~1"]);
        git(&work, &["update-ref", "-d", "refs/remotes/origin/q"]);
        git(&work, &["reflog", "expire", "--expire=now", "--all"]);
        git(&work, &["gc", "-q", "--prune=now"]);
        let proxy = fake_tool_path().display().to_string().replace('\\', "/");
        git(
            &work,
            &[
                "config",
                "remote.origin.uploadpack",
                &format!("\"{proxy}\" --upload-pack-head refs/heads/q:refs/heads/victim"),
            ],
        );
        let before = git(&work, &["rev-parse", "victim"]);
        let repo = Repo::discover(&work).unwrap().unwrap();
        let said = fetch_tip(&repo);
        assert_eq!(git(&work, &["rev-parse", "victim"]), before, "{said:?}");
        assert!(said.is_err(), "{said:?}");
    }
}
