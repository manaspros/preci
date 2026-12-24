//! CODEOWNER overrides: who let a flagged change through, by a PR review or the override label.
//!
//! An override lets a PR pass that would otherwise fail, so every doubt means "no override". Only a
//! passing problem (the forge is down or limits us) is an error, so that the caller tries again.
//!
//! The rules follow those of each forge. GitHub's:
//! - <https://docs.github.com/en/repositories/managing-your-repositorys-settings-and-features/customizing-your-repository/about-code-owners>
//! - <https://docs.github.com/en/rest/pulls/reviews#list-reviews-for-a-pull-request>
//! - <https://docs.github.com/en/pull-requests/how-tos/review-pull-requests/approving-a-pull-request-with-required-reviews>
//!
//! GitLab's file has sections, which each have to agree, and other patterns:
//! <https://docs.gitlab.com/user/project/codeowners/reference/>. Bitbucket's reads like GitHub's:
//! <https://support.atlassian.com/bitbucket-cloud/docs/set-up-and-use-code-owners/>

use std::collections::HashMap;
use std::sync::OnceLock;

use anyhow::Result;
use axum::Router;
use preci_core::repo_name::RepoName;
use regex::Regex;

use crate::app::{App, PullRequest};
use crate::forge::{self, Forge, ForgeError, Kind};
use crate::github;

/// Applied by a CODEOWNER, this counts as their approval of the PR's current head.
pub const OVERRIDE_LABEL: &str = "preci-override";

/// Where a forge looks for the file. It uses the first one that exists.
fn locations(forge: Kind) -> &'static [&'static str] {
    match forge {
        Kind::Github => &[".github/CODEOWNERS", "CODEOWNERS", "docs/CODEOWNERS"],
        Kind::Gitlab => &["CODEOWNERS", "docs/CODEOWNERS", ".gitlab/CODEOWNERS"],
        Kind::Bitbucket => &[".bitbucket/CODEOWNERS"],
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Override {
    pub login: String,
    pub source: OverrideSource,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverrideSource {
    Review,
    Label,
}

/// Whether the files are overridden, and if not, what is missing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Answer {
    /// Every file has an owner who approved. Never empty.
    Active(Vec<Override>),
    /// Why there is no override and what to do, for the check's text.
    Missing(String),
    /// The same when nobody can approve, because a branch has no CODEOWNERS file.
    NoOwners(String),
}

/// Non-empty only when every file in `files` has an owner who approved.
pub fn active(app: &App, repo: &str, pr: &PullRequest, files: &[String]) -> Result<Vec<Override>> {
    Ok(match check(app, repo, pr, files)? {
        Answer::Active(overrides) => overrides,
        Answer::Missing(_) | Answer::NoOwners(_) => Vec::new(),
    })
}

/// Like [`active`], but says what is missing.
pub fn check(app: &App, repo: &str, pr: &PullRequest, files: &[String]) -> Result<Answer> {
    let missing = |why: String| Ok(Answer::Missing(why));
    if files.is_empty() {
        return missing("There is no file to approve.".into());
    }
    let (Some(name), false) = (RepoName::parse(repo), pr.head_sha.is_empty()) else {
        return missing(format!("`{repo}` or its PR can't be read."));
    };
    if let Err(no) = forge::find(app, &name)
        && no.error != ForgeError::Unavailable
    {
        return missing(format!("{} {}", no.what, no.next));
    }
    let Some(forge) = certain(forge::for_repo(app, &name))? else {
        return missing("preci's GitHub App can't read this repo. Install it on the repo.".into());
    };
    let (forge, kind) = (forge.as_ref(), forge.kind());
    let Some(default) = certain(forge.default_branch())? else {
        return missing("The repo's default branch can't be read.".into());
    };

    // Forges use the base branch's copy. The check is posted on the commit, so it also counts for
    // other PRs with the same head. An owner under the default branch's copy must therefore agree
    // too, or a PR into a branch with a CODEOWNERS file of one's own would be enough.
    let mut copies = vec![(default.name.clone(), default.sha)];
    if pr.base_ref != default.name {
        copies.push((pr.base_ref.clone(), format!("refs/heads/{}", pr.base_ref)));
    }
    let mut codeowners = Vec::new();
    for (branch, rev) in copies {
        match read_codeowners(forge, &rev)? {
            Found::File(path, rules) => {
                if let Some(line) = &rules.unclear {
                    return missing(format!(
                        "preci can't tell which files the line `{line}` of `{path}` on `{branch}` is about, \
                         so nobody can approve this. Write its path without `[ ]`."
                    ));
                }
                codeowners.push((branch, rules));
            }
            Found::Nothing => {
                return Ok(Answer::NoOwners(format!(
                    "`{branch}` has no CODEOWNERS file, so nobody can approve this. \
                     Add `{}` on `{branch}` with an owner for {}.",
                    locations(kind)[0],
                    list(files)
                )));
            }
            Found::Unreadable(path) => {
                return missing(format!(
                    "`{path}` on `{branch}` can't be read, so nobody can approve this. \
                     It must be UTF-8 text of at most 1 MB."
                ));
            }
        }
    }

    let Some(reviews) = certain(forge.reviews(pr.number))? else {
        return missing("The PR's reviews can't be read.".into());
    };
    let latest = latest_reviews(&reviews);
    let approvers: Vec<&str> = latest
        .iter()
        .filter(|review| {
            review.state.eq_ignore_ascii_case("APPROVED") && review.commit_id == pr.head_sha
        })
        .map(|review| review.login.as_str())
        .collect();
    let refused = |login: &str| {
        latest.iter().any(|review| {
            review.login.eq_ignore_ascii_case(login)
                && review.state.eq_ignore_ascii_case("CHANGES_REQUESTED")
        })
    };
    let labelers = certain(forge.label_appliers(pr.number, OVERRIDE_LABEL, &pr.head_sha))?;
    let mut labelers = labelers.unwrap_or_default();
    if labelers.iter().any(|login| refused(login)) {
        labelers.clear();
    }

    let mut people = People {
        forge,
        kind,
        org: name.slug().split('/').next().unwrap_or_default(),
        author: &pr.author,
        writers: HashMap::new(),
        members: HashMap::new(),
        teams: HashMap::new(),
    };
    let mut found: Vec<Override> = Vec::new();
    let mut lacking = Vec::new();
    for file in files {
        for (branch, rules) in &codeowners {
            let needs = rules.needs(file);
            if needs.is_empty() {
                lacking.push(no_owner(file, branch));
                break;
            }
            let mut by = Vec::new();
            for Need {
                owners,
                people: wanted,
            } in needs
            {
                let agreed = people.approval(owners, wanted, &approvers, &labelers)?;
                if agreed.is_empty() {
                    lacking.push(match (owners.is_empty(), wanted) {
                        (true, _) => no_owner(file, branch),
                        (false, 1) => {
                            format!("`{file}` needs the approval of {}.", owners.join(" or "))
                        }
                        (false, _) => format!(
                            "`{file}` needs the approval of {wanted} people out of {}.",
                            owners.join(", ")
                        ),
                    });
                    by.clear();
                    break;
                }
                by.extend(agreed);
            }
            if by.is_empty() {
                break;
            }
            for one in by {
                if !found.contains(&one) {
                    found.push(one);
                }
            }
        }
    }
    if lacking.is_empty() {
        return Ok(Answer::Active(found));
    }
    let more = lacking.len().saturating_sub(SHOWN);
    lacking.truncate(SHOWN);
    if more > 0 {
        lacking.push(format!("{more} more files need one too."));
    }
    let how = match kind {
        Kind::Github | Kind::Gitlab => format!(
            "An owner other than the PR's author, with write access, has to approve the newest \
             commit in a review or add the `{OVERRIDE_LABEL}` label to it. If someone else already \
             added the label to this commit, use a review."
        ),
        Kind::Bitbucket => {
            "An owner other than the PR's author, with write access, has to approve \
             the PR after its newest commit. Groups in CODEOWNERS can't approve here, because \
             Bitbucket doesn't tell who is in them. Name people by their account's UUID, as in \
             `@{1b2c…}`."
                .into()
        }
    };
    missing(format!("{} {how}", lacking.join(" ")))
}

fn no_owner(file: &str, branch: &str) -> String {
    format!("`{file}` has no owner in CODEOWNERS on `{branch}`; add one there.")
}

/// How many files a message names.
const SHOWN: usize = 5;

fn list(files: &[String]) -> String {
    let mut names: Vec<String> = files
        .iter()
        .take(SHOWN)
        .map(|file| format!("`{file}`"))
        .collect();
    if files.len() > SHOWN {
        names.push(format!("{} more", files.len() - SHOWN));
    }
    names.join(", ")
}

/// `None` when the forge gave no usable answer and asking again won't help.
fn certain<T>(answer: github::Result<T>) -> Result<Option<T>> {
    match answer {
        Ok(value) => Ok(Some(value)),
        Err(error @ (ForgeError::Unavailable | ForgeError::RateLimited { .. })) => {
            Err(error.into())
        }
        Err(error) => {
            tracing::warn!("no override, because the forge's answer can't be used: {error}");
            Ok(None)
        }
    }
}

enum Found {
    File(&'static str, Codeowners),
    Nothing,
    Unreadable(&'static str),
}

fn read_codeowners(forge: &dyn Forge, rev: &str) -> Result<Found> {
    for path in locations(forge.kind()) {
        match certain(forge.file(path, rev))? {
            Some(Some(text)) => {
                return Ok(Found::File(path, Codeowners::parse(forge.kind(), &text)));
            }
            Some(None) => {}
            // It exists or may exist, so the next location doesn't count.
            None => return Ok(Found::Unreadable(path)),
        }
    }
    Ok(Found::Nothing)
}

/// Each person's newest review that says yes or no. Comments don't change an earlier answer.
/// `reviews` is oldest first. A dismissed review stays in the list with the state `DISMISSED`.
fn latest_reviews(reviews: &[github::Review]) -> Vec<&github::Review> {
    let mut latest: Vec<&github::Review> = Vec::new();
    for review in reviews {
        let state = review.state.to_ascii_uppercase();
        if state == "COMMENTED" || state == "PENDING" {
            continue;
        }
        latest.retain(|earlier| !earlier.login.eq_ignore_ascii_case(&review.login));
        latest.push(review);
    }
    latest
}

/// Decides who may approve what. Remembers the forge's answers for one check.
struct People<'a> {
    forge: &'a dyn Forge,
    kind: Kind,
    /// The repo's owner. On GitHub, only its teams can own code.
    org: &'a str,
    author: &'a str,
    writers: HashMap<String, bool>,
    /// By organization, team and login.
    members: HashMap<[String; 3], bool>,
    /// By organization and team.
    teams: HashMap<[String; 2], bool>,
}

impl People<'_> {
    /// Who of these owners approved, if at least `wanted` did. Empty otherwise.
    fn approval(
        &mut self,
        owners: &[String],
        wanted: usize,
        approvers: &[&str],
        labelers: &[String],
    ) -> Result<Vec<Override>> {
        let mut found: Vec<Override> = Vec::new();
        for login in approvers {
            if self.is_owner(owners, login)? {
                found.push(Override {
                    login: login.to_string(),
                    source: OverrideSource::Review,
                });
                if found.len() >= wanted {
                    return Ok(found);
                }
            }
        }
        // The label may have been removed and added again, and GitHub doesn't say whose is there
        // now. So everyone who added it at this head must be an owner.
        for login in labelers {
            if !self.is_owner(owners, login)? {
                return Ok(Vec::new());
            }
        }
        for login in labelers {
            if !found
                .iter()
                .any(|one| one.login.eq_ignore_ascii_case(login))
            {
                found.push(Override {
                    login: login.clone(),
                    source: OverrideSource::Label,
                });
            }
        }
        if found.len() < wanted {
            found.clear();
        }
        Ok(found)
    }

    fn is_owner(&mut self, owners: &[String], login: &str) -> Result<bool> {
        // A deleted account shows up as "ghost".
        if login.eq_ignore_ascii_case(self.author) || login.eq_ignore_ascii_case("ghost") {
            return Ok(false);
        }
        let mut named = false;
        for owner in owners {
            // An email address can't be matched to a login, so it names nobody here.
            let Some(owner) = owner.strip_prefix('@') else {
                continue;
            };
            named = match (self.kind, owner.split_once('/')) {
                (Kind::Github, Some((org, team))) => {
                    org.eq_ignore_ascii_case(self.org) && self.in_team(org, team, login)?
                }
                (Kind::Gitlab, Some((group, rest))) => self.in_team(group, rest, login)?,
                // `@name` is a person or a group there. `@@role` names nobody here.
                (Kind::Gitlab, None) => {
                    !owner.starts_with('@')
                        && (owner.eq_ignore_ascii_case(login) || self.in_team(owner, "", login)?)
                }
                // Nobody can tell who is in it.
                (Kind::Bitbucket, Some(_)) => false,
                (Kind::Bitbucket, None) => {
                    owner.trim_matches(['{', '}']).eq_ignore_ascii_case(login)
                }
                (Kind::Github, None) => owner.eq_ignore_ascii_case(login),
            };
            if named {
                break;
            }
        }
        Ok(named && self.can_write(login)?)
    }

    fn in_team(&mut self, org: &str, team: &str, login: &str) -> Result<bool> {
        let key = [org, team, login].map(str::to_ascii_lowercase);
        if let Some(known) = self.members.get(&key) {
            return Ok(*known);
        }
        let is = certain(self.forge.in_team(org, team, login))? == Some(true)
            && self.can_own(org, team)?;
        self.members.insert(key, is);
        Ok(is)
    }

    fn can_own(&mut self, org: &str, team: &str) -> Result<bool> {
        let key = [org, team].map(str::to_ascii_lowercase);
        if let Some(known) = self.teams.get(&key) {
            return Ok(*known);
        }
        let can = certain(self.forge.team_can_own(org, team))? == Some(true);
        self.teams.insert(key, can);
        Ok(can)
    }

    fn can_write(&mut self, login: &str) -> Result<bool> {
        let key = login.to_ascii_lowercase();
        if let Some(known) = self.writers.get(&key) {
            return Ok(*known);
        }
        let can = certain(self.forge.can_write(login))? == Some(true);
        self.writers.insert(key, can);
        Ok(can)
    }
}

/// The owners of `path` on GitHub, as written in the file: `@login`, `@org/team` or an email address.
pub fn owners(codeowners: &str, path: &str) -> Vec<String> {
    let file = Codeowners::parse(Kind::Github, codeowners);
    let needs = file.needs(path);
    needs
        .first()
        .map_or(Vec::new(), |need| need.owners.to_vec())
}

struct Codeowners {
    /// One, except on GitLab.
    sections: Vec<Section>,
    /// A line that the forge follows and that can't be read here.
    unclear: Option<String>,
}

struct Section {
    /// In lower case. Empty for the lines before the first heading.
    name: String,
    rules: Vec<Rule>,
    /// Own the files of lines that name nobody.
    owners: Vec<String>,
    /// How many of the owners have to approve.
    people: usize,
}

struct Rule {
    pattern: Regex,
    owners: Vec<String>,
    /// Takes files out of the section for good.
    excludes: bool,
}

/// Who has to approve a file: `people` of `owners`.
struct Need<'a> {
    owners: &'a [String],
    people: usize,
}

impl Section {
    fn new(name: String) -> Self {
        Self {
            name,
            rules: Vec::new(),
            owners: Vec::new(),
            people: 1,
        }
    }

    fn need(&self, path: &str) -> Option<Need<'_>> {
        let mut matching = self.rules.iter().filter(|rule| rule.pattern.is_match(path));
        if matching.clone().any(|rule| rule.excludes) {
            return None;
        }
        // The last matching pattern decides, also when it names nobody.
        let last = matching.next_back()?;
        let owners = if last.owners.is_empty() {
            &self.owners
        } else {
            &last.owners
        };
        Some(Need {
            owners,
            people: self.people,
        })
    }
}

impl Codeowners {
    fn parse(forge: Kind, text: &str) -> Self {
        let text = text.strip_prefix('\u{feff}').unwrap_or(text);
        let mut file = Self {
            sections: vec![Section::new(String::new())],
            unclear: None,
        };
        let mut current = 0;
        for line in text.lines().map(str::trim) {
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if forge != Kind::Gitlab {
                file.sections[current].rules.extend(rule(forge, line));
            } else if let Some(heading) = heading(line) {
                current = file.enter(heading);
            } else if let Some(rule) = rule(forge, line) {
                file.sections[current].rules.push(rule);
            } else {
                file.unclear.get_or_insert_with(|| line.into());
            }
        }
        file
    }

    /// Sections of the same name are one. Those that GitLab calls optional count here too: this is
    /// about letting a change through that would otherwise fail.
    fn enter(&mut self, heading: Section) -> usize {
        let known = self.sections.iter().position(|s| s.name == heading.name);
        let Some(index) = known else {
            self.sections.push(heading);
            return self.sections.len() - 1;
        };
        let section = &mut self.sections[index];
        section.people = section.people.max(heading.people);
        if section.owners != heading.owners {
            // Which of the two holds for which line isn't documented.
            section
                .owners
                .retain(|owner| heading.owners.contains(owner));
        }
        index
    }

    /// What it takes to approve `path`. Empty if nobody owns it.
    fn needs(&self, path: &str) -> Vec<Need<'_>> {
        // Submissions name the files. Another spelling of a path could match another owner.
        let plain =
            !path.contains('\\') && path.split('/').all(|part| !matches!(part, "" | "." | ".."));
        if !plain {
            return Vec::new();
        }
        self.sections.iter().filter_map(|s| s.need(path)).collect()
    }
}

/// `[Name]`, `^[Name]`, `[Name][2]`, each with the owners of its lines after it.
fn heading(line: &str) -> Option<Section> {
    static HEADING: OnceLock<Regex> = OnceLock::new();
    let heading = HEADING.get_or_init(|| {
        Regex::new(r"\A\^?\[([^\[\]]+)\](?:\[([0-9]+)\])?(?:\s+(.*))?\z").expect("a valid pattern")
    });
    let found = heading.captures(line)?;
    let mut section = Section::new(found[1].trim().to_lowercase());
    if let Some(people) = found.get(2) {
        section.people = people.as_str().parse().unwrap_or(usize::MAX).max(1);
    }
    let rest = found.get(3).map_or("", |rest| rest.as_str());
    section.owners = named(Kind::Gitlab, rest);
    Some(section)
}

/// The owners at the end of a line. None if one of the words names nobody.
fn named(forge: Kind, words: &str) -> Vec<String> {
    let owners: Vec<String> = words
        .split_whitespace()
        .take_while(|word| !word.starts_with('#'))
        .map(Into::into)
        .collect();
    // GitHub skips such a line. Its files then keep an earlier owner; here they have none.
    if owners.iter().all(|owner| is_owner_name(forge, owner)) {
        owners
    } else {
        Vec::new()
    }
}

fn rule(forge: Kind, line: &str) -> Option<Rule> {
    let mut escaped = false;
    let end = line
        .find(|c: char| {
            let ends = c.is_whitespace() && !escaped;
            escaped = c == '\\' && !escaped;
            ends
        })
        .unwrap_or(line.len());
    let (pattern, rest) = line.split_at(end);
    let excluded = pattern.strip_prefix('!').filter(|_| forge == Kind::Gitlab);
    Some(Rule {
        pattern: match forge {
            Kind::Gitlab => compile_gitlab(excluded.unwrap_or(pattern))?,
            Kind::Github | Kind::Bitbucket => compile(pattern)?,
        },
        owners: named(forge, rest),
        excludes: excluded.is_some(),
    })
}

fn is_owner_name(forge: Kind, word: &str) -> bool {
    let plain = |part: &str, extra: &str| {
        !part.is_empty()
            && part
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || extra.contains(c))
    };
    let Some(name) = word.strip_prefix('@') else {
        return word.split_once('@').is_some_and(|(user, host)| {
            !user.is_empty() && !host.is_empty() && !host.contains('@')
        });
    };
    match (forge, name.split_once('/')) {
        (Kind::Github, Some((org, team))) => plain(org, "-_") && plain(team, "-_."),
        (Kind::Github, None) => plain(name, "-_"),
        // Groups can be in groups, and `@@developer` is a role.
        (Kind::Gitlab, _) => {
            let name = name.strip_prefix('@').unwrap_or(name);
            name.split('/').all(|part| plain(part, "-_."))
        }
        // With how many of them to ask: `@acme/web:random(2)`.
        (Kind::Bitbucket, Some((workspace, group))) => {
            let group = group.split_once(':').map_or(group, |(group, _)| group);
            plain(workspace, "-_") && plain(group, "-_.")
        }
        (Kind::Bitbucket, None) => {
            let uuid = name
                .strip_prefix('{')
                .and_then(|name| name.strip_suffix('}'));
            plain(uuid.unwrap_or(name), "-_.")
        }
    }
}

/// A path of GitLab's file, which Ruby's `fnmatch` reads there. `None` if it can't be read here.
///
/// Without a slash at the start it matches at any depth. It matches a folder's files only with a
/// slash at the end, and `**` spans folders only as `**/`.
fn compile_gitlab(pattern: &str) -> Option<Regex> {
    if pattern == "/" {
        return Regex::new(r"(?s)\A.+\z").ok();
    }
    let (body, folder) = match pattern.strip_suffix('/') {
        Some(body) => (body, true),
        None => (pattern, false),
    };
    let anchored = body.starts_with('/');
    let body = body.strip_prefix('/').unwrap_or(body);
    let mut regex = String::from(r"(?s)\A");
    if !anchored {
        regex.push_str("(?:.*/)?");
    }
    let mut parts = body.split('/').peekable();
    while let Some(part) = parts.next() {
        let more = parts.peek().is_some();
        match part {
            "" => return None,
            "**" if more => regex.push_str("(?:.*/)?"),
            _ => {
                glob(part, &mut regex)?;
                if more {
                    regex.push('/');
                }
            }
        }
    }
    if folder {
        regex.push_str("/.+");
    }
    regex.push_str(r"\z");
    Regex::new(&regex).ok()
}

/// A gitignore pattern, without what GitHub leaves out: `!`, `[ ]` and a leading `\#`.
/// `None` for a pattern that isn't supported: it matches nothing, as on GitHub.
fn compile(pattern: &str) -> Option<Regex> {
    if pattern.starts_with('!') || pattern.starts_with("\\#") {
        return None;
    }
    let (body, folder) = match pattern.strip_suffix('/') {
        Some(body) => (body, true),
        None => (pattern, false),
    };
    // A slash at the start or in the middle ties the pattern to the root.
    let anchored = body.contains('/');
    let body = body.strip_prefix('/').unwrap_or(body);
    let mut regex = String::from(r"(?s)\A");
    if !anchored {
        regex.push_str("(?:.*/)?");
    }
    let last = body.rsplit('/').next().unwrap_or_default();
    let mut parts = body.split('/').peekable();
    while let Some(part) = parts.next() {
        let more = parts.peek().is_some();
        match part {
            "" => return None,
            "**" if more => regex.push_str("(?:.*/)?"),
            "**" => regex.push_str(".+"),
            _ => {
                glob(part, &mut regex)?;
                if more {
                    regex.push('/');
                }
            }
        }
    }
    regex.push_str(match (folder, last) {
        (true, _) => "/.+",
        (false, "**") => "",
        // Unlike in gitignore, `docs/*` leaves out files deeper down.
        (false, "*") if anchored => "",
        (false, _) => "(?:/.+)?",
    });
    regex.push_str(r"\z");
    Regex::new(&regex).ok()
}

/// One part of a path. Its wildcards don't match a slash.
fn glob(part: &str, regex: &mut String) -> Option<()> {
    let mut chars = part.chars();
    while let Some(c) = chars.next() {
        match c {
            '*' => regex.push_str("[^/]*"),
            '?' => regex.push_str("[^/]"),
            '[' | ']' => return None,
            '\\' => regex.push_str(&regex::escape(chars.next()?.encode_utf8(&mut [0; 4]))),
            _ => regex.push_str(&regex::escape(c.encode_utf8(&mut [0; 4]))),
        }
    }
    Some(())
}

pub fn routes() -> Router<App> {
    Router::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The owners of each section that has a say about `path`, and how many have to agree.
    fn gitlab(file: &str, path: &str) -> Vec<(String, usize)> {
        let file = Codeowners::parse(Kind::Gitlab, file);
        assert_eq!(file.unclear, None);
        let needs = file.needs(path);
        needs
            .iter()
            .map(|need| (need.owners.join(" "), need.people))
            .collect()
    }

    fn one(owners: &str) -> Vec<(String, usize)> {
        vec![(owners.into(), 1)]
    }

    #[test]
    fn gitlab_asks_every_section() {
        let file = "* @admin\n[README Owners]\nREADME.md @user1 @user2\ninternal/README.md @user4\n\
                    [README other owners]\nREADME.md @user3\n";
        // The example in GitLab's documentation.
        let all = |names: [&str; 3]| names.map(|name| (name.to_string(), 1)).to_vec();
        assert_eq!(
            gitlab(file, "README.md"),
            all(["@admin", "@user1 @user2", "@user3"])
        );
        assert_eq!(
            gitlab(file, "internal/README.md"),
            all(["@admin", "@user4", "@user3"])
        );
        assert_eq!(gitlab(file, "a.rs"), one("@admin"));
    }

    #[test]
    fn gitlab_sections_have_defaults_counts_and_twins() {
        let file = "[Docs] @docs-team\ndocs/\nREADME.md @boss\n^[Go][2] @go.team @@maintainer\n*.go\n\
                    [docs][3] @docs-team\nmore.md\n[Nobody]\n*.sql\n";
        assert_eq!(gitlab(file, "docs/a/b.md"), [("@docs-team".into(), 3)]);
        assert_eq!(gitlab(file, "README.md"), [("@boss".into(), 3)]);
        assert_eq!(gitlab(file, "more.md"), [("@docs-team".into(), 3)]);
        assert_eq!(
            gitlab(file, "x/a.go"),
            [("@go.team @@maintainer".into(), 2)]
        );
        assert_eq!(gitlab(file, "a.sql"), one(""));
        assert!(gitlab(file, "a.rs").is_empty());
    }

    #[test]
    fn gitlab_exclusions_last() {
        let file = "* @all\n!*.rb\n/special/*.rb @ruby\n[Config]\n/config/ @ops\n";
        assert!(gitlab(file, "special/a.rb").is_empty());
        assert_eq!(gitlab(file, "config/a.rb"), one("@ops"));
        assert_eq!(gitlab(file, "a.py"), one("@all"));
    }

    #[test]
    fn gitlab_patterns() {
        let table: &[(&str, &[&str], &[&str])] = &[
            ("*", &["a", "a/b/.c"], &[]),
            ("/README.md", &["README.md"], &["docs/README.md"]),
            (
                "internal/README.md",
                &["internal/README.md", "docs/internal/README.md"],
                &["README.md"],
            ),
            ("/docs/", &["docs/a", "docs/a/b"], &["docs", "x/docs/a"]),
            ("docs", &["docs", "x/docs"], &["docs/a"]),
            ("/docs/*", &["docs/a.md"], &["docs/api/a.md"]),
            ("/docs/**", &["docs/index.md"], &["docs/api/index.md"]),
            ("/docs/**/*", &["docs/a.md", "docs/api/a.md"], &["a.md"]),
            (
                "/docs/**/index.md",
                &["docs/index.md", "docs/a/b/index.md"],
                &["docs/a.md"],
            ),
            (
                "/docs/*/README.md",
                &["docs/api/README.md"],
                &["docs/README.md", "docs/a/b/README.md"],
            ),
            ("/docs/*spec*", &["docs/qa_specs.rb"], &["docs/a/spec"]),
            ("path\\ with\\ spaces/", &["path with spaces/a"], &["path"]),
            ("/", &["a", "a/b"], &[]),
        ];
        for (pattern, yes, no) in table {
            let file = format!("{pattern} @owner\n");
            for path in *yes {
                assert_eq!(
                    gitlab(&file, path),
                    one("@owner"),
                    "`{pattern}` and `{path}`"
                );
            }
            for path in *no {
                assert!(gitlab(&file, path).is_empty(), "`{pattern}` and `{path}`");
            }
        }
    }

    #[test]
    fn gitlab_lines_that_cannot_be_read_are_known() {
        for line in [
            "/src/[ab].rs @boss",
            "[Open @boss",
            "a//b @boss",
            "![x] @boss",
        ] {
            let file = Codeowners::parse(Kind::Gitlab, &format!("* @all\n{line}\n"));
            assert_eq!(file.unclear.as_deref(), Some(line));
        }
        // GitHub doesn't follow such a line either.
        let file = Codeowners::parse(Kind::Github, "* @all\n/src/[ab].rs @boss\n");
        assert_eq!(file.unclear, None);
    }

    #[test]
    fn owner_names_of_each_forge() {
        for (forge, good, bad) in [
            (
                Kind::Github,
                vec!["@a", "@a/b.c", "a@b.c"],
                vec!["@a/b/c", "@@a", "@a.b", "@{a}"],
            ),
            (
                Kind::Gitlab,
                vec!["@a.b", "@a/b/c", "@@owner", "a@b.c"],
                vec!["@", "@a//b", "@{a}", "a"],
            ),
            (
                Kind::Bitbucket,
                vec!["@{1b-2c}", "@1b-2c", "@w/g:random(2)", "@teams/x:all"],
                vec!["@w/g/h", "@{a", "@@a"],
            ),
        ] {
            for name in good {
                assert!(is_owner_name(forge, name), "{forge:?} {name}");
            }
            for name in bad {
                assert!(!is_owner_name(forge, name), "{forge:?} {name}");
            }
        }
    }
}
