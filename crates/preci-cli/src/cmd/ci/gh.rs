//! The user's `gh`, asked one thing at a time through `gh api`, with a time limit.

use preci_core::proc::Held;
use std::collections::HashSet;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use preci_core::git::Repo;
use preci_core::paths::PreciPaths;
use preci_core::proc::command;
use preci_core::repo_name::RepoName;
use serde_json::Value;

use super::hosted_log::clean_name;

/// A log can be large and a line slow. Anything longer is a stuck `gh`.
const LIMIT: Duration = Duration::from_secs(60);
/// The longest JSON answer that is read.
const MAX_JSON: u64 = 20 * 1024 * 1024;
/// The most pages of 100 that one list is read for. GitHub serves no more of a filtered list.
const MAX_PAGES: usize = 10;

/// A list read page by page.
pub(crate) struct Listed {
    pub items: Vec<Value>,
    /// How many there are, when not all of them were read.
    pub unread_of: Option<usize>,
}

#[derive(Debug)]
pub(crate) enum GhError {
    Missing,
    LoggedOut,
    /// GitHub no longer keeps it (HTTP 410).
    Gone,
    NotFound,
    /// The login may not read this kind of thing.
    NoRight,
    /// The organization wants single sign-on, and nobody allowed this login there yet.
    NoSso,
    /// GitHub answers no more questions of this login for a while.
    RateLimited,
    Other(String),
}

pub(crate) struct Gh {
    root: PathBuf,
    scratch: PathBuf,
    host: String,
    slug: String,
    /// The preci command that was running, for messages.
    again: String,
    limit: Duration,
}

fn program() -> std::ffi::OsString {
    #[cfg(debug_assertions)]
    if let Some(stub) = std::env::var_os("PRECI_TEST_GH") {
        return stub;
    }
    "gh".into()
}

impl Gh {
    pub fn new(repo: &Repo, name: &RepoName, again: &str) -> Gh {
        Gh {
            root: repo.root.clone(),
            scratch: PreciPaths::for_repo(repo).state.join("tmp"),
            host: name.host().to_string(),
            slug: name.slug().to_string(),
            again: again.to_string(),
            limit: LIMIT,
        }
    }

    /// Wait at most this long for each answer.
    pub fn with_limit(self, limit: Duration) -> Gh {
        Gh { limit, ..self }
    }

    /// `GET repos/<owner>/<name>[/<rest>]` as JSON.
    pub fn json(&self, rest: &str) -> Result<Value, GhError> {
        self.json_at(&self.path_of(rest))
    }

    /// How long GitHub refuses to answer after [`GhError::RateLimited`]. To ask for that doesn't
    /// count against the limit.
    pub fn refused_for(&self) -> Duration {
        let core = self
            .json_at("rate_limit")
            .map(|v| v["resources"]["core"].clone())
            .unwrap_or_default();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        match (core["remaining"].as_u64(), core["reset"].as_u64()) {
            (Some(0), Some(reset)) => Duration::from_secs(reset.saturating_sub(now) + 1),
            // The limit for many questions in a short time. GitHub asks for a minute at least.
            _ => Duration::from_secs(60),
        }
    }

    /// The command with which a person asks the same as [`Gh::json`].
    pub fn command(&self, rest: &str) -> String {
        let host = match self.host.as_str() {
            "github.com" => String::new(),
            host => format!("--hostname {host} "),
        };
        format!("gh api {host}{}", self.path_of(rest))
    }

    fn path_of(&self, rest: &str) -> String {
        match rest {
            "" => format!("repos/{}", self.slug),
            _ => format!("repos/{}/{rest}", self.slug),
        }
    }

    fn json_at(&self, path: &str) -> Result<Value, GhError> {
        let out = self.scratch_file("json")?;
        let answer = self.get_at(path, &out).and_then(|()| {
            let big = |e: std::io::Error| GhError::Other(e.to_string());
            if fs::metadata(&out).map_err(big)?.len() > MAX_JSON {
                return Err(GhError::Other("its answer is too large".into()));
            }
            serde_json::from_slice(&fs::read(&out).map_err(big)?)
                .map_err(|_| GhError::Other("its answer was not JSON".into()))
        });
        let _ = fs::remove_file(&out);
        answer
    }

    /// The list under `key` at `rest`, from all its pages.
    pub fn list(&self, rest: &str, key: &str) -> Result<Listed, GhError> {
        let mut items = Vec::new();
        let mut seen = HashSet::new();
        let (mut total, mut complete) = (0, false);
        let and = if rest.contains('?') { '&' } else { '?' };
        for page in 1..=MAX_PAGES {
            let answer = self.json(&format!("{rest}{and}per_page=100&page={page}"))?;
            let got = answer[key].as_array().cloned().unwrap_or_default();
            total = answer["total_count"].as_u64().unwrap_or(0) as usize;
            let (empty, short) = (got.is_empty(), got.len() < 100);
            // A new run moves the others down, so one can come twice.
            items.extend(got.into_iter().filter(|i| seen.insert(i["id"].as_u64())));
            complete = if total > 0 {
                items.len() >= total
            } else {
                short
            };
            if complete || empty {
                break;
            }
        }
        let unread_of = (!complete).then(|| total.max(items.len() + 1));
        Ok(Listed { items, unread_of })
    }

    /// The answer to `GET repos/<owner>/<name>[/<rest>]`, written to `out` as it is.
    pub fn get(&self, rest: &str, out: &Path) -> Result<(), GhError> {
        self.get_at(&self.path_of(rest), out)
    }

    fn get_at(&self, path: &str, out: &Path) -> Result<(), GhError> {
        let mut args = vec!["api"];
        if self.host != "github.com" {
            args.extend(["--hostname", &self.host]);
        }
        args.push(path);
        self.run(&args, out)
    }

    /// Turn a workflow on or off, for everyone who uses the repo.
    pub fn switch_workflow(&self, id: u64, on: bool) -> Result<(), GhError> {
        let verb = if on { "enable" } else { "disable" };
        self.change(&["workflow", verb, &id.to_string()])
    }

    /// Set a variable that the workflows of the repo can read.
    pub fn set_variable(&self, name: &str, value: &str) -> Result<(), GhError> {
        self.change(&["variable", "set", name, "--body", value])
    }

    pub fn delete_variable(&self, name: &str) -> Result<(), GhError> {
        self.change(&["variable", "delete", name])
    }

    /// How much the variables of the organization take that the workflows of this repo see. Not every
    /// login may ask.
    pub fn size_of_organization_variables(&self) -> usize {
        let all = self
            .list_of("actions/organization-variables")
            .unwrap_or_default();
        all.iter().map(size_of_variable).sum()
    }

    /// All variables of the repo. GitHub sends at most 30 at a time and keeps at most 500.
    pub fn variables(&self) -> Result<Vec<Value>, GhError> {
        self.list_of("actions/variables")
    }

    fn list_of(&self, rest: &str) -> Result<Vec<Value>, GhError> {
        let mut all = Vec::new();
        for page in 1..=34 {
            let answer = self.json(&format!("{rest}?per_page=30&page={page}"))?;
            let got = answer["variables"].as_array().cloned().unwrap_or_default();
            let last = got.len() < 30;
            all.extend(got);
            if last {
                break;
            }
        }
        Ok(all)
    }

    /// A command that changes something in this repo.
    fn change(&self, args: &[&str]) -> Result<(), GhError> {
        let repo = match self.host.as_str() {
            "github.com" => self.slug.clone(),
            host => format!("{host}/{}", self.slug),
        };
        let out = self.scratch_file("out")?;
        let done = self.run(&[args, &["-R", &repo]].concat(), &out);
        let _ = fs::remove_file(&out);
        done
    }

    fn run(&self, args: &[&str], out: &Path) -> Result<(), GhError> {
        let failed = |e: std::io::Error| GhError::Other(e.to_string());
        let errors = self.scratch_file("err")?;
        let mut cmd = command(program());
        cmd.current_dir(&self.root)
            .args(args)
            .env("GH_PROMPT_DISABLED", "1")
            .stdin(Stdio::null())
            .stdout(File::create(out).map_err(failed)?)
            .stderr(File::create(&errors).map_err(failed)?);
        // To start it can take long, too, on a busy computer.
        let started = Instant::now();
        let mut child = cmd.held_spawn().map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => GhError::Missing,
            _ => failed(e),
        })?;
        let status = loop {
            if let Some(status) = child.try_wait().map_err(failed)? {
                break status;
            }
            if started.elapsed() > self.limit {
                let _ = child.kill();
                let _ = child.wait();
                return Err(GhError::Other(format!(
                    "it did not answer within {} seconds",
                    self.limit.as_secs()
                )));
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        let said = String::from_utf8_lossy(&fs::read(&errors).unwrap_or_default()).into_owned();
        let _ = fs::remove_file(&errors);
        if status.success() {
            Ok(())
        } else {
            Err(classify(&said))
        }
    }

    pub fn scratch_file(&self, kind: &str) -> Result<PathBuf, GhError> {
        use std::sync::atomic::{AtomicU32, Ordering};
        static NEXT: AtomicU32 = AtomicU32::new(0);
        fs::create_dir_all(&self.scratch).map_err(|e| GhError::Other(e.to_string()))?;
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        Ok(self
            .scratch
            .join(format!("gh-{}-{n}.{kind}", std::process::id())))
    }

    /// The message for a failed question, ending with the next command.
    pub fn explain(&self, error: &GhError) -> String {
        match error {
            GhError::Missing => format!(
                "`gh` is not installed. Get it from https://cli.github.com, then run `{}`.",
                self.again
            ),
            GhError::LoggedOut => "`gh` is not logged in. Run `gh auth login`.".into(),
            GhError::Gone => format!(
                "GitHub no longer keeps that (expired or deleted). Run `{}` for a newer run.",
                self.again
            ),
            GhError::NotFound => format!(
                "GitHub has no such run or pull request in {}, or your `gh` login cannot see it. Run `gh auth status`.",
                self.slug
            ),
            GhError::NoRight => format!(
                "your `gh` login has no right to read that in {}. Run `gh auth status`.",
                self.slug
            ),
            GhError::NoSso => format!(
                "the organization of {} wants single sign-on, and your `gh` login is not authorized for it. If `gh` uses a token of yours, authorize that token for the organization in your GitHub settings. Else run `gh auth refresh`.",
                self.slug
            ),
            GhError::RateLimited => {
                "GitHub answers no more questions of your login for a while. Run `gh api rate_limit` to see until when.".into()
            }
            GhError::Other(why) => format!(
                "`gh` could not answer: {}. Run `gh api repos/{}` to see why.",
                why.trim_end_matches('.'),
                self.slug
            ),
        }
    }
}

/// What a variable counts for in the space that GitHub has for them.
pub(crate) fn size_of_variable(variable: &Value) -> usize {
    let len = |key: &str| variable[key].as_str().unwrap_or_default().len();
    len("name") + len("value")
}

fn classify(said: &str) -> GhError {
    let low = said.to_ascii_lowercase();
    let has = |words: &str| low.contains(words);
    if has("saml enforcement") || has("saml sso") {
        GhError::NoSso
    } else if has("rate limit") || has("http 429") {
        GhError::RateLimited
    } else if has("gh auth login") || has("not logged") || has("http 401") || has("bad credentials")
    {
        GhError::LoggedOut
    } else if has("http 410") {
        GhError::Gone
    } else if has("http 404") || has("no commit found") {
        GhError::NotFound
    } else if has("http 403") && (has("not accessible") || has("must have")) {
        GhError::NoRight
    } else {
        GhError::Other(clean_name(said.lines().next().unwrap_or("it failed")))
    }
}
