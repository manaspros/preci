//! `when:`: whether this change needs a check at all. Whatever can't be answered runs the check.

use indexmap::IndexMap;
use preci_core::config::CheckDef;
use preci_core::git::{Changed, Repo};
use preci_core::repo_name::RepoName;
use preci_when::{Change, When};

/// What the conditions of a run are asked about. `None`: not known.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Facts {
    pub repo: Option<String>,
    pub branch: Option<String>,
    pub files: Option<Vec<String>>,
    /// One of `files` stands for a folder, so nobody knows which files changed: see
    /// [`Changed::folders`].
    pub vague: bool,
}

impl Facts {
    /// Look things up, if one of `checks` has a condition. `at` is the commit to compare with
    /// `base`; without it the working copy counts, with its uncommitted files.
    pub fn of(
        repo: &Repo,
        name: Option<&RepoName>,
        base: Option<&str>,
        head: &str,
        committed_only: bool,
        checks: &IndexMap<String, CheckDef>,
    ) -> Facts {
        if checks.values().all(|def| def.when.is_none()) {
            return Facts::default();
        }
        let of_remote = || RepoName::of_remote(repo, "origin");
        let name = name.cloned().or_else(of_remote);
        // A base that is `HEAD` itself says nothing about what changed.
        let base = base.filter(|b| *b != head);
        let changed: Option<Changed> = base.and_then(|b| match committed_only {
            true => repo.changed_between(b, head).ok(),
            false => repo.changed(b).ok(),
        });
        Facts {
            repo: name.as_ref().map(|n| n.short().to_string()),
            branch: repo.current_branch().ok().flatten(),
            vague: changed.as_ref().is_some_and(|c| !c.folders.is_empty()),
            files: changed.map(|c| c.files.into_iter().collect()),
        }
    }
}

/// Whether the check runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Answer {
    Run,
    /// It runs, but someone should look at the condition.
    RunAnyway(String),
    Skip,
}

pub(crate) fn ask(name: &str, condition: &str, facts: &Facts) -> Answer {
    let when = match When::parse(condition) {
        Ok(when) => when,
        Err(e) => {
            return Answer::RunAnyway(format!(
                "`{name}` runs although it has a `when`, because its condition {e}. Fix it, then run `preci run`"
            ));
        }
    };
    // CEL has no other way to spell a name, so a condition without the word doesn't use it.
    let unknown = |fact: &Option<String>, word: &str| fact.is_none() && condition.contains(word);
    if unknown(&facts.repo, "repo") || unknown(&facts.branch, "branch") {
        return Answer::Run;
    }
    if facts.vague && condition.contains("files") {
        return Answer::Run;
    }
    let change = Change {
        repo: facts.repo.clone().unwrap_or_default(),
        branch: facts.branch.clone().unwrap_or_default(),
        files: facts.files.clone(),
    };
    match when.holds(&change) {
        true => Answer::Run,
        false => Answer::Skip,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn facts() -> Facts {
        Facts {
            repo: Some("acme/web".into()),
            branch: Some("feature".into()),
            files: Some(vec!["docs/a.md".into()]),
            vague: false,
        }
    }

    #[test]
    fn only_a_plain_false_skips() {
        let ask = |c: &str| ask("t", c, &facts());
        assert_eq!(ask("branch == 'main'"), Answer::Skip);
        assert_eq!(ask("branch == 'feature'"), Answer::Run);
        assert_eq!(ask("files.exists(f, f.startsWith('ml/'))"), Answer::Skip);
        // No boolean, and an error while it runs.
        assert_eq!(ask("branch"), Answer::Run);
        assert_eq!(ask("files[7] == 'x'"), Answer::Run);
        assert!(matches!(ask("branch =="), Answer::RunAnyway(_)));
        assert!(matches!(ask("author == 'me'"), Answer::RunAnyway(_)));
    }

    #[test]
    fn what_is_not_known_runs_the_check() {
        let none = |change: fn(&mut Facts)| {
            let mut f = facts();
            change(&mut f);
            f
        };
        let no_branch = none(|f| f.branch = None);
        assert_eq!(ask("t", "branch == 'main'", &no_branch), Answer::Run);
        assert_eq!(ask("t", "repo == 'acme/other'", &no_branch), Answer::Skip);
        let no_repo = none(|f| f.repo = None);
        assert_eq!(ask("t", "repo == 'acme/other'", &no_repo), Answer::Run);
        let no_files = none(|f| f.files = None);
        assert_eq!(ask("t", "branch == 'main'", &no_files), Answer::Run);
        let vague = none(|f| f.vague = true);
        let about_files = "files.exists(f, f.startsWith('ml/'))";
        assert_eq!(ask("t", about_files, &vague), Answer::Run);
        assert_eq!(ask("t", "branch == 'main'", &vague), Answer::Skip);
    }

    #[test]
    fn names_are_written_as_in_the_policy_files() {
        let name = |s: &str| RepoName::parse(s).unwrap().short().to_string();
        assert_eq!(name("acme/web"), "acme/web");
        assert_eq!(name("github.com/acme/web"), "acme/web");
        assert_eq!(name("gitlab.com/acme/web"), "gitlab.com/acme/web");
    }
}
