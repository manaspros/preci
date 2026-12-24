//! One repo of the org on GitLab, and one on Bitbucket, next to those on GitHub.

use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use preci_stubs::bitbucket::StubBitbucket;
use preci_stubs::gitlab::StubGitlab;

use crate::hosts::slashes;
use crate::operator::{admin_with, database};
use crate::org::{Org, Repo, VERIFIED, plain};

/// The same name on every forge, on purpose.
const SLUG: &str = "acme/shop";
/// Where the clock of the Bitbucket stub starts.
const BITBUCKET_START: i64 = 1_800_000_000;
/// Only stops a hung test; nothing is measured against it.
const HANG: Duration = Duration::from_secs(120);

enum Stub {
    Gitlab(StubGitlab),
    Bitbucket(StubBitbucket),
}

pub struct ForgeRepo {
    stub: Stub,
    pub repo: Repo,
    /// With the host, as preci prints it.
    pub name: &'static str,
}

/// What `preci/verified` shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shown {
    Running,
    Green,
    Red,
}

impl ForgeRepo {
    pub const GITLAB: &str = "127.0.0.1/acme/shop";
    pub const BITBUCKET: &str = "bitbucket.org/acme/shop";

    /// Connects a GitLab server. Its host is the address of the stub.
    pub fn gitlab(org: &Org, files: &[(&str, &str)]) -> ForgeRepo {
        let gl = StubGitlab::start();
        let secrets = [
            ("--token-file", gl.token()),
            ("--signing-token-file", gl.signing_token()),
        ];
        admin_with(org, &["gitlab", "--url", &gl.url()], &secrets);
        let hook = format!("{}/webhooks/gitlab", org.server.url);
        gl.webhook_target(&hook, gl.signing_token());
        let repo = new_repo(org, "gitlab", Self::GITLAB, files);
        gl.add_repo(SLUG, &repo.bare);
        gl.add_developer(SLUG, "dev-a");
        gl.require_pipelines(SLUG, true);
        ForgeRepo {
            stub: Stub::Gitlab(gl),
            repo,
            name: Self::GITLAB,
        }
    }

    /// Connects a Bitbucket workspace. There is only one Bitbucket, so its address is no setting of
    /// the product: the test writes the stub's into the server's database.
    pub fn bitbucket(org: &Org, files: &[(&str, &str)]) -> ForgeRepo {
        let bb = StubBitbucket::start();
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("a clock");
        bb.advance(now.as_secs().cast_signed() - BITBUCKET_START);
        let saved = database(org).execute(
            "INSERT INTO settings (key, value) VALUES ('bitbucket_api_url', ?1)",
            [bb.api_url()],
        );
        assert_eq!(saved.expect("save the stub's address"), 1);
        let secrets = [
            ("--token-file", bb.token()),
            ("--webhook-secret-file", bb.webhook_secret()),
        ];
        admin_with(org, &["bitbucket", "--workspace", "acme"], &secrets);
        let repo = new_repo(org, "bitbucket", Self::BITBUCKET, files);
        bb.add_repo(SLUG, &repo.bare);
        bb.set_permission("dev-a", "write");
        ForgeRepo {
            stub: Stub::Bitbucket(bb),
            repo,
            name: Self::BITBUCKET,
        }
    }

    pub fn address(&self) -> String {
        address(self.name)
    }

    /// Pushes the current branch and opens its pull request.
    pub fn push_and_open(&self, org: &Org, branch: &str) -> u64 {
        org.git(&self.repo.dir, &["push", "-q", "-u", "origin", "HEAD"]);
        match &self.stub {
            Stub::Gitlab(gl) => {
                gl.sync(SLUG);
                gl.open_pr(SLUG, branch, "dev-a", false)
            }
            Stub::Bitbucket(bb) => bb.open_pr(SLUG, branch, "dev-a", false),
        }
    }

    fn shown(&self, sha: &str) -> Option<(Shown, String)> {
        let (state, text) = match &self.stub {
            Stub::Gitlab(gl) => {
                let status = gl.statuses(sha, VERIFIED).pop()?;
                (status.state, status.description)
            }
            Stub::Bitbucket(bb) => {
                let status = bb.statuses(SLUG, sha).pop()?;
                (status.state, status.description)
            }
        };
        let shown = match state.as_str() {
            "running" | "INPROGRESS" => Shown::Running,
            "success" | "SUCCESSFUL" => Shown::Green,
            "failed" | "FAILED" => Shown::Red,
            other => panic!("a state that preci never posts: {other}"),
        };
        Some((shown, text))
    }

    /// Waits until `preci/verified` is `want` and says `why`. Green instead of red ends it at once.
    #[track_caller]
    pub fn wait_shown(&self, sha: &str, want: Shown, why: &str) {
        let started = Instant::now();
        loop {
            let now = self.shown(sha);
            if now
                .as_ref()
                .is_some_and(|(shown, text)| *shown == want && plain(text).contains(why))
            {
                return;
            }
            let wrong = want == Shown::Red
                && now
                    .as_ref()
                    .is_some_and(|(shown, _)| *shown == Shown::Green);
            assert!(
                !wrong && started.elapsed() < HANG,
                "{} at {sha} should be {want:?} with {why:?}, and is {now:?}",
                self.name
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Whether GitLab would merge. Bitbucket's stub has no merge rules.
    pub fn mergeable(&self, pr: u64) -> Option<Result<(), String>> {
        match &self.stub {
            Stub::Gitlab(gl) => Some(gl.mergeable(SLUG, pr)),
            Stub::Bitbucket(_) => None,
        }
    }

    pub fn unknown_requests(&self) -> Vec<String> {
        match &self.stub {
            Stub::Gitlab(gl) => gl.unknown_requests(),
            // This stub answers them with 501, which preci takes for a failure, and keeps no list.
            Stub::Bitbucket(_) => Vec::new(),
        }
    }
}

fn address(name: &str) -> String {
    format!("https://{name}.git")
}

/// A bare repo with `files` on `main`, and a clone of it that knows it by its forge's address.
fn new_repo(org: &Org, folder: &str, name: &str, files: &[(&str, &str)]) -> Repo {
    let root = org.machine.root.path();
    let repo = Repo {
        slug: SLUG,
        dir: root.join("src").join(folder),
        bare: root.join(folder).join("shop.git"),
    };
    for dir in [&repo.dir, &repo.bare] {
        std::fs::create_dir_all(dir).expect("create folders");
    }
    let address = address(name);
    org.git(&repo.bare, &["init", "-q", "--bare", "-b", "main"]);
    let instead = format!("url.{}.insteadOf", slashes(&repo.bare));
    org.git(root, &["config", "--global", &instead, &address]);
    org.git(&repo.dir, &["init", "-q", "-b", "main"]);
    for (path, text) in files {
        repo.write(path, text);
    }
    org.commit(&repo, "A shop");
    org.git(&repo.dir, &["remote", "add", "origin", &address]);
    org.git(&repo.dir, &["push", "-q", "-u", "origin", "main"]);
    org.git(&repo.dir, &["remote", "set-head", "origin", "main"]);
    repo
}
