//! Which CI files the commits of a push change, and whether they change anything else.
//!
//! A push of only such files goes ahead without running the checks: what it changes counts once it
//! is merged, and running the old checks says nothing about it.
//!
//! The answer comes from the two trees, not from file names in a message or from the working copy.
//! Whatever is not plainly a CI file counts as something else.

use preci_core::config::parse_config;
use preci_core::git::Repo;
use preci_core::policy::PolicySet;
use preci_core::proc::{Held, Input};
use preci_guard::GuardConfig;

const REPO_CONFIG: &str = ".preci.yml";

/// What lies between the default branch and `HEAD`.
#[derive(Debug, Default)]
pub(crate) struct Change {
    /// The CI files that change, by path.
    pub ci: Vec<String>,
    /// Whether anything else changes.
    pub other: bool,
    base: String,
    /// The default branch, without its remote.
    branch: String,
}

/// `None` when git can't tell, or when the branch has no common commit with the default branch.
pub(crate) fn of_head(repo: &Repo) -> Option<Change> {
    // From where the branch began: what others merged since is not a change of this push.
    let (base, branch) = crate::resolve::base_and_branch(repo)?;
    let mut cmd = repo.command();
    // Without rename detection, a file that moves is one that goes and one that comes.
    cmd.args(["diff-tree", "-r", "-z", "--raw", "--no-renames"]);
    let out = cmd.args([&base, "HEAD"]).held_output(Input::Nothing).ok()?;
    if !out.status.success() {
        return None;
    }
    let central = is_central(repo, &base);
    let mut change = Change {
        base,
        branch: branch
            .split_once('/')
            .map_or(branch.as_str(), |(_, name)| name)
            .to_string(),
        ..Change::default()
    };
    // `:<old mode> <new mode> <old id> <new id> <letter>`, then the path.
    let mut fields = out.stdout.split(|b| *b == 0).filter(|f| !f.is_empty());
    while let Some(about) = fields.next() {
        let about = std::str::from_utf8(about).ok()?.strip_prefix(':')?;
        let mut modes = about.split(' ').take(2);
        let plain = modes.all(|mode| matches!(mode, "000000" | "100644" | "100755"));
        match std::str::from_utf8(fields.next()?) {
            Ok(path) if plain && is_ci_file(path, central) => change.ci.push(path.to_string()),
            _ => change.other = true,
        }
    }
    Some(change)
}

/// Whether `path` says which checks run, and is nothing else. Scripts next to workflows are not
/// on the list, because checks can call them.
pub(crate) fn is_ci_file(path: &str, in_central_repo: bool) -> bool {
    let yaml =
        |name: &str| !name.contains('/') && (name.ends_with(".yml") || name.ends_with(".yaml"));
    if matches!(path, REPO_CONFIG | ".gitlab-ci.yml") {
        return true;
    }
    if path.strip_prefix(".github/workflows/").is_some_and(yaml) {
        return true;
    }
    in_central_repo
        && (matches!(path, "org.yml" | "quarantine.yml")
            || path.strip_prefix("teams/").is_some_and(yaml)
            || path
                .strip_prefix("repos/")
                .is_some_and(|rest| yaml(rest.rsplit('/').next().unwrap_or(rest))))
}

/// Whether this repo holds shared checks. A file called `org.yml` is not enough: it has to be one
/// that preci can read, on the base branch.
fn is_central(repo: &Repo, base: &str) -> bool {
    let Some(text) = repo.show(base, "org.yml").ok().flatten() else {
        return false;
    };
    PolicySet::from_files(&[("org.yml".to_string(), text)].into()).is_ok()
}

/// An error when the push would replace a good `.preci.yml` with one that can't be read.
pub(crate) fn no_mistake(repo: &Repo) -> anyhow::Result<()> {
    if crate::resolve::has_approved(repo)?
        && let Some(text) = crate::resolve::config_at(repo, Some("HEAD"))?
    {
        parse_config(&text)?;
    }
    Ok(())
}

impl Change {
    /// Whether the push can go ahead without a run.
    pub fn is_only_ci(&self, repo: &Repo) -> bool {
        if self.other || self.ci.is_empty() {
            return false;
        }
        // A mistake in it would hold up everyone's pushes, so it gets the usual message.
        !self.ci.iter().any(|path| path == REPO_CONFIG)
            || match repo.show("HEAD", REPO_CONFIG) {
                Ok(Some(text)) => parse_config(&text).is_ok_and(|config| {
                    // With `org` or `shared`, other names can come from there.
                    config.org.is_some() || config.shared.is_some() || config.check_names().is_ok()
                }),
                Ok(None) => true,
                Err(_) => false,
            }
    }

    fn files(&self) -> String {
        const NAMED: usize = 3;
        const MAX_PATH: usize = 50;
        let short = |path: &String| match path.chars().count() {
            0..=MAX_PATH => path.clone(),
            n => format!("…{}", path.chars().skip(n - MAX_PATH).collect::<String>()),
        };
        let named: Vec<String> = self.ci.iter().take(NAMED).map(short).collect();
        let mut named = named.join(", ");
        if self.ci.len() > NAMED {
            named.push_str(&format!(" and {} more", self.ci.len() - NAMED));
        }
        named
    }

    /// What to say about a push that goes ahead, with what the guard finds in it.
    pub fn goes_ahead(&self, repo: &Repo, guard: Option<&GuardConfig>) -> String {
        let mut text = format!(
            "preci: this push changes only CI files ({}), so the checks did not run. The change counts once its pull request is merged to `{}`.\n",
            self.files(),
            self.branch
        );
        let found = guard.map(|cfg| preci_guard::evaluate(repo, Some(&self.base), cfg, None, None));
        for flag in found.unwrap_or_default() {
            text.push_str(&format!(
                "test guard: {}\n",
                preci_digest::guard_finding(&flag)
            ));
        }
        text
    }

    /// Said with the result of a push that changes other files, too.
    pub fn remark(&self, repo: &Repo) -> Option<String> {
        if self.ci.is_empty() || !self.other {
            return None;
        }
        let branch = &self.branch;
        let has_first =
            self.ci.iter().any(|path| path == REPO_CONFIG) && crate::resolve::has_no_config(repo);
        if has_first {
            return Some(format!(
                "`{branch}` has no .preci.yml yet, so the one of this push was used; it counts for everyone once its pull request is merged"
            ));
        }
        crate::resolve::has_approved(repo).ok()?.then(|| {
            format!(
                "this push also changes CI files ({}): the checks that ran are the approved ones from `{branch}`, without that change, which counts once its pull request is merged; to send it on its own, run `preci propose`",
                self.files()
            )
        })
    }
}
