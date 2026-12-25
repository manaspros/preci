//! One name per hosted repo, however its URL is written.

use crate::proc::{Held, Input};
use std::fmt;
use std::net::IpAddr;

use serde::{Serialize, Serializer};

use crate::git::Repo;

const GITHUB: &str = "github.com";
const GITLAB: &str = "gitlab.com";
const BITBUCKET: &str = "bitbucket.org";

/// A hosted repo as `<host>/<owner>/<name>`, always lowercase: `github.com/acme/app`.
///
/// GitLab has groups in groups, so `owner` can have more than one part there:
/// `gitlab.example.com/group/sub/app`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RepoName(String);

impl RepoName {
    /// Read `owner/name` (on github.com), `host/owner/name`, or an https, ssh or
    /// `git@host:owner/name` URL. `None` for anything else, such as a folder.
    ///
    /// Also `None`: a web address with a port of its own. A name has no room for the port, so the
    /// repo would pass for one of another server on that host. The port of SSH doesn't matter: it
    /// says nothing about the web address.
    ///
    /// Without a URL around it, a host needs a dot: `group/sub/app` is a path on some GitLab, and
    /// must not read as the repo `sub/app` of a host named `group`.
    pub fn parse(s: &str) -> Option<Self> {
        let s = s.trim();
        Self::from_url(s).or_else(|| {
            let (first, rest) = s.split_once('/')?;
            if !rest.contains('/') {
                return Self::build(GITHUB, s);
            }
            let is_host = first.contains('.') || first.eq_ignore_ascii_case("localhost");
            is_host.then(|| Self::build(first, rest))?
        })
    }

    /// Read `owner/name` (on github.com) or `host/owner/name` and nothing else: no URL, no folder,
    /// and no part that git could take for an option or a path.
    pub fn parse_plain(s: &str) -> Option<Self> {
        let plain = |part: &str| is_name(part) && !part.starts_with(['-', '.']);
        s.split('/').all(plain).then(|| Self::parse(s))?
    }

    /// The repo that pushes to `remote` go to, from the URL as it is configured.
    ///
    /// `git remote get-url` would apply `insteadOf`, so a clone behind a mirror would get the
    /// mirror's name. The rewritten URL is used only for a shorthand such as `gh:acme/app`.
    pub fn of_remote(repo: &Repo, remote: &str) -> Option<Self> {
        let get = |key: &str| {
            git_line(
                repo,
                &["config", "--get", &format!("remote.{remote}.{key}")],
            )
        };
        let configured = Self::from_url(&get("pushurl").or_else(|| get("url"))?)?;
        if configured.host().contains('.') {
            return Some(configured);
        }
        git_line(repo, &["remote", "get-url", "--push", remote])
            .and_then(|url| Self::from_url(&url))
            .or(Some(configured))
    }

    /// The name as people write it in policy files and conditions: github.com goes without saying.
    pub fn short(&self) -> &str {
        match self.host() {
            GITHUB => self.slug(),
            _ => &self.0,
        }
    }

    /// `owner/name`, without the host. Two forges can have the same one.
    pub fn slug(&self) -> &str {
        self.0.split_once('/').map_or("", |(_, slug)| slug)
    }

    /// Which forge the repo is on: `github.com`, or the host of a GitLab server.
    pub fn host(&self) -> &str {
        self.0.split_once('/').map_or("", |(host, _)| host)
    }

    fn from_url(url: &str) -> Option<Self> {
        let (authority, path) = match url.split_once("://") {
            Some((scheme, rest)) => {
                let known = ["https", "http", "ssh", "git", "git+ssh"];
                if !known.iter().any(|k| scheme.eq_ignore_ascii_case(k)) {
                    return None;
                }
                rest.split_once('/')?
            }
            // `git@host:owner/name`. One letter before the colon is a Windows drive.
            None => url.split_once(':').filter(|(host, _)| host.len() > 1)?,
        };
        let host = authority.rsplit('@').next()?;
        let (host, port) = match host.split_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (host, None),
        };
        let scheme = url.split_once("://").map(|(s, _)| s.to_ascii_lowercase());
        let usual = match scheme.as_deref() {
            Some("https") => port.is_none_or(|port| port == "443"),
            Some("http") => port.is_none_or(|port| port == "80"),
            _ => true,
        };
        (usual || is_this_computer(host)).then(|| Self::build(host, path))?
    }

    fn build(host: &str, path: &str) -> Option<Self> {
        let host = host.to_ascii_lowercase();
        let host = match host.as_str() {
            "www.github.com" | "ssh.github.com" => GITHUB,
            // SSH on port 443, for networks that block port 22.
            "altssh.gitlab.com" => GITLAB,
            "altssh.bitbucket.org" => BITBUCKET,
            other => other,
        };
        let path = path.trim_matches('/').to_ascii_lowercase();
        let path = path.strip_suffix(".git").unwrap_or(&path);
        let depth = path.split('/').count();
        let nests = host != GITHUB && host != BITBUCKET;
        (depth == 2 || (nests && depth > 2))
            .then(|| format!("{host}/{path}"))
            // GitLab puts `/-/` between a project and its pages, so that isn't a name either.
            .filter(|full| full.split('/').all(|part| is_name(part) && part != "-"))
            .map(Self)
    }
}

impl fmt::Display for RepoName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

fn is_this_computer(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost")
        || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

impl Serialize for RepoName {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&self.0)
    }
}

fn is_name(part: &str) -> bool {
    !part.is_empty()
        && part != "."
        && part != ".."
        && part
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

fn git_line(repo: &Repo, args: &[&str]) -> Option<String> {
    let out = repo.command().args(args).held_output(Input::Nothing).ok()?;
    let line = String::from_utf8(out.stdout).ok()?.trim().to_string();
    (out.status.success() && !line.is_empty()).then_some(line)
}
