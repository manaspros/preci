//! CODEOWNER overrides: whose approval counts, for which files, on which commit.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

use preci_server::app::PullRequest;
use preci_server::github::{self, Credentials, GithubError};
use preci_server::jobs::{Job, Jobs};
use preci_server::overrides::{
    Answer, OVERRIDE_LABEL, Override, OverrideSource, active, check, owners,
};
use preci_server::testutil::{START, test_app};
use preci_server::{App, router};
use preci_stubs::StubGithub;

const REPO: &str = "acme/app";
const FULL: &str = "github.com/acme/app";

// ---- the file ----

#[test]
fn last_matching_pattern_wins() {
    let file = "* @all\n*.js @js #comment\n/src/ @src\n";
    assert_eq!(owners(file, "README.md"), ["@all"]);
    assert_eq!(owners(file, "lib/a.js"), ["@js"]);
    assert_eq!(owners(file, "src/a.js"), ["@src"]);
    assert_eq!(owners("*.js @src\n* @all @more", "a.js"), ["@all", "@more"]);
    // One line per owner doesn't add up.
    assert_eq!(owners("*.js @one\n*.js @two", "a.js"), ["@two"]);
}

#[test]
fn pattern_without_owner_clears_owners() {
    let file = "/apps/ @octocat\n/apps/github\n/apps/docs # nobody\n";
    assert_eq!(owners(file, "apps/a.rs"), ["@octocat"]);
    assert!(owners(file, "apps/github").is_empty());
    assert!(owners(file, "apps/github/a.rs").is_empty());
    assert!(owners(file, "apps/docs/a.md").is_empty());
}

#[test]
fn pattern_forms() {
    let table: &[(&str, &[&str], &[&str])] = &[
        ("*", &["a", "a/b/c.rs", ".env"], &[]),
        ("*.js", &["a.js", "x/y/a.js"], &["a.jsx", "a.js.map", "ajs"]),
        (
            "/build/",
            &["build/a", "build/x/a"],
            &["build", "x/build/a", "builds/a"],
        ),
        (
            "docs/*",
            &["docs/a.md"],
            &["docs/x/a.md", "x/docs/a.md", "docs"],
        ),
        ("/*", &["a.md"], &["docs/a.md"]),
        ("apps/", &["apps/a", "x/apps/y/a"], &["apps", "myapps/a"]),
        (
            "**/logs",
            &["logs/a", "build/logs/a", "deeply/nested/logs"],
            &["logs2/a", "mylogs"],
        ),
        (
            "/apps/github",
            &["apps/github", "apps/github/a"],
            &["x/apps/github", "apps/github2"],
        ),
        ("docs/*.md", &["docs/a.md"], &["docs/x/a.md"]),
        ("src/**", &["src/a", "src/x/a"], &["src", "x/src/a"]),
        ("a/**/z", &["a/z", "a/b/z", "a/b/c/z"], &["a/bz", "az"]),
        ("a?.rs", &["ab.rs", "x/ab.rs"], &["a.rs", "a/.rs"]),
        (
            "my\\ file.txt",
            &["my file.txt"],
            &["my", "file.txt", "my\\ file.txt"],
        ),
        ("a.b", &["a.b"], &["axb"]),
        // Paths are case sensitive.
        ("/Docs/", &["Docs/a"], &["docs/a"]),
        // Not supported by GitHub.
        ("!a.rs", &[], &["a.rs", "!a.rs", "b.rs"]),
        ("[ab].rs", &[], &["a.rs", "[ab].rs"]),
        ("\\#a", &[], &["#a", "\\#a"]),
        ("/", &[], &["a", "a/b"]),
        ("a//b", &[], &["a/b"]),
        ("a\\", &[], &["a", "a\\"]),
    ];
    for (pattern, yes, no) in table {
        let file = format!("{pattern} @owner\n");
        for path in *yes {
            assert_eq!(owners(&file, path), ["@owner"], "`{pattern}` and `{path}`");
        }
        for path in *no {
            assert!(owners(&file, path).is_empty(), "`{pattern}` and `{path}`");
        }
    }
}

#[test]
fn odd_lines_and_paths_grant_nothing() {
    // Line endings, a byte order mark, tabs and indentation don't matter.
    assert_eq!(
        owners("\u{feff}*\t@a  @b\r\n  /x @c\r\n", "y"),
        ["@a", "@b"]
    );
    assert_eq!(
        owners("*.go docs@example.com", "a.go"),
        ["docs@example.com"]
    );
    assert_eq!(owners("* @acme/web.ui_x", "a"), ["@acme/web.ui_x"]);
    // A word that names nobody spoils its line, and an earlier owner doesn't step in.
    for bad in [
        "owner",
        "@",
        "@a/",
        "@/b",
        "@a/b/c",
        "@a#b",
        "@bot[bot]",
        "@a,@b",
    ] {
        assert!(
            owners(&format!("* @all\n*.rs @a {bad}"), "a.rs").is_empty(),
            "{bad}"
        );
    }
    // Other spellings of a path that has another owner.
    let file = "* @all\n/secret/ @boss\n";
    for path in [
        "",
        "/secret/a",
        "./secret/a",
        "x/../secret/a",
        "secret//a",
        "secret\\a",
        "secret/",
    ] {
        assert!(owners(file, path).is_empty(), "{path}");
    }
}

// ---- against the stub GitHub ----

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .args(["-c", "user.name=dev", "-c", "user.email=dev@acme.test"])
        .args(["-c", "commit.gpgsign=false", "-c", "core.autocrlf=false"])
        .args(args)
        .output()
        .unwrap();
    let error = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "git {args:?}: {error}");
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// `app.git` with `main` and `feat/x`, and a clone `work`. Made once and copied for each test.
fn template() -> &'static Path {
    static TEMPLATE: OnceLock<tempfile::TempDir> = OnceLock::new();
    let dir = TEMPLATE.get_or_init(|| {
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().join("work");
        std::fs::create_dir(&work).unwrap();
        git(&work, &["init", "-q", "-b", "main"]);
        std::fs::write(work.join("a.rs"), "one").unwrap();
        git(&work, &["add", "."]);
        git(&work, &["commit", "-qm", "one"]);
        git(dir.path(), &["clone", "-q", "--bare", "work", "app.git"]);
        git(&work, &["remote", "add", "origin", "../app.git"]);
        git(&work, &["checkout", "-qb", "feat/x"]);
        std::fs::write(work.join("a.rs"), "two").unwrap();
        git(&work, &["commit", "-qam", "two"]);
        git(&work, &["push", "-q", "origin", "HEAD"]);
        dir
    });
    dir.path()
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let to = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &to);
        } else {
            std::fs::copy(entry.path(), to).unwrap();
        }
    }
}

/// A PR by `dev` from `feat/x` into `main`, and a server that gets the stub's webhooks.
/// `owner`, `second` and `outsider` have write access.
struct World {
    app: App,
    gh: StubGithub,
    work: PathBuf,
    pr: u64,
    _live: tokio::runtime::Runtime,
    _dir: tempfile::TempDir,
}

/// The files are committed to `main`.
fn world(files: &[(&str, &str)]) -> World {
    let dir = tempfile::tempdir().unwrap();
    copy_dir(template(), dir.path());
    let gh = StubGithub::start();
    gh.set_time(START);
    gh.add_repo(REPO, &dir.path().join("app.git"));
    let mut app = test_app();
    app.urls.github_api = gh.url();
    app.urls.github = gh.url();
    let credentials = Credentials {
        app_id: gh.app_id(),
        client_id: gh.client_id().into(),
        slug: "preci-stub".into(),
        private_key: gh.private_key_pem().into(),
        webhook_secret: gh.webhook_secret().into(),
    };
    credentials.save(app.store.as_ref()).unwrap();
    // Only webhooks: evaluating commits isn't what is tested here.
    app.jobs = Jobs::with_handler(app.clock.clone(), |app, job| match job {
        Job::Webhook { delivery } => github::handle_delivery(app, delivery),
        _ => Ok(()),
    });

    let live = tokio::runtime::Runtime::new().unwrap();
    let listener = live
        .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
        .unwrap();
    let hook = format!("http://{}/webhooks/github", listener.local_addr().unwrap());
    let routes = router(app.clone());
    live.spawn(async move { axum::serve(listener, routes).await });
    gh.webhook_target(&hook, gh.webhook_secret());

    for login in ["owner", "second", "outsider", "dev"] {
        gh.set_permission(REPO, login, "write");
    }
    let mut w = World {
        app,
        gh,
        work: dir.path().join("work"),
        pr: 0,
        _live: live,
        _dir: dir,
    };
    if !files.is_empty() {
        w.commit("main", files);
    }
    w.pr = w.gh.open_pr(REPO, "feat/x", "dev", false);
    w
}

/// CODEOWNERS with this text on `main`.
fn owned(codeowners: &str) -> World {
    world(&[(".github/CODEOWNERS", codeowners)])
}

impl World {
    fn commit(&self, branch: &str, files: &[(&str, &str)]) -> String {
        git(&self.work, &["checkout", "-q", branch]);
        for (path, text) in files {
            let path = self.work.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        git(&self.work, &["add", "."]);
        git(&self.work, &["commit", "-qm", "change"]);
        git(&self.work, &["push", "-q", "origin", "HEAD"]);
        git(&self.work, &["rev-parse", "HEAD"])
    }

    /// Read from the file, since starting git is slow on Windows.
    fn head(&self) -> String {
        let head = std::fs::read_to_string(self.work.join(".git/refs/heads/feat/x")).unwrap();
        head.trim().to_string()
    }

    fn pull(&self) -> PullRequest {
        PullRequest {
            number: self.pr,
            author: "dev".into(),
            head_sha: self.head(),
            head_ref: "feat/x".into(),
            base_ref: "main".into(),
            from_fork: false,
            fork_hidden: false,
        }
    }

    fn review(&self, login: &str, state: &str) {
        self.gh.review(REPO, self.pr, login, state);
    }

    fn label(&self, login: &str) {
        self.gh.label(REPO, self.pr, login, OVERRIDE_LABEL);
        self.app.jobs.run_due(&self.app).unwrap();
    }

    fn unlabel(&self, login: &str) {
        self.gh.unlabel(REPO, self.pr, login, OVERRIDE_LABEL);
        self.app.jobs.run_due(&self.app).unwrap();
    }

    fn active(&self, files: &[&str]) -> Vec<Override> {
        let files: Vec<String> = files.iter().map(ToString::to_string).collect();
        active(&self.app, FULL, &self.pull(), &files).unwrap()
    }

    fn missing(&self, files: &[&str]) -> String {
        let files: Vec<String> = files.iter().map(ToString::to_string).collect();
        match check(&self.app, FULL, &self.pull(), &files).unwrap() {
            Answer::Missing(why) | Answer::NoOwners(why) => why,
            Answer::Active(by) => panic!("overridden by {by:?}"),
        }
    }
}

fn review_by(login: &str) -> Override {
    Override {
        login: login.into(),
        source: OverrideSource::Review,
    }
}

fn label_by(login: &str) -> Override {
    Override {
        login: login.into(),
        source: OverrideSource::Label,
    }
}

#[test]
fn codeowners_read_from_default_branch() {
    let w = owned("* @owner\n");
    // The PR makes someone else the owner.
    w.commit("feat/x", &[(".github/CODEOWNERS", "* @outsider\n")]);
    w.review("outsider", "approved");
    assert!(w.active(&["a.rs"]).is_empty());
    w.review("owner", "approved");
    assert_eq!(w.active(&["a.rs"]), [review_by("owner")]);
}

#[test]
fn pr_into_another_branch_needs_owners_of_both() {
    let w = owned("* @owner\n");
    git(&w.work, &["checkout", "-qb", "side", "main"]);
    w.commit("side", &[(".github/CODEOWNERS", "* @outsider\n")]);
    let pr = PullRequest {
        base_ref: "side".into(),
        ..w.pull()
    };
    let files = ["a.rs".to_string()];
    let by = || active(&w.app, FULL, &pr, &files).unwrap();
    w.review("outsider", "approved");
    assert!(by().is_empty(), "the default branch names another owner");
    w.review("owner", "approved");
    assert_eq!(by(), [review_by("owner"), review_by("outsider")]);
    let gone = PullRequest {
        base_ref: "gone".into(),
        ..pr.clone()
    };
    assert!(active(&w.app, FULL, &gone, &files).unwrap().is_empty());
}

#[test]
fn codeowners_search_order() {
    let w = world(&[("docs/CODEOWNERS", "* @owner\n")]);
    w.review("owner", "approved");
    assert_eq!(w.active(&["a.rs"]), [review_by("owner")]);
    w.commit("main", &[("CODEOWNERS", "* @second\n")]);
    assert!(w.active(&["a.rs"]).is_empty());
    w.review("second", "approved");
    assert_eq!(w.active(&["a.rs"]), [review_by("second")]);
    // An empty file is still the one that counts.
    w.commit("main", &[(".github/CODEOWNERS", "")]);
    assert!(w.active(&["a.rs"]).is_empty());
}

#[test]
fn unreadable_codeowners_means_no_override() {
    // The next location is fine, but GitHub wouldn't use it.
    let w = world(&[("CODEOWNERS", "* @owner\n")]);
    w.review("owner", "approved");
    assert_eq!(w.active(&["a.rs"]).len(), 1);

    let large = format!("* @owner\n{}", "# filler\n".repeat(120_000));
    w.commit("main", &[(".github/CODEOWNERS", &large)]);
    assert!(w.active(&["a.rs"]).is_empty());
    assert!(w.missing(&["a.rs"]).contains("can't be read"));

    std::fs::write(w.work.join(".github/CODEOWNERS"), b"* @owner\n# \xff\n").unwrap();
    w.commit("main", &[]);
    assert!(w.active(&["a.rs"]).is_empty());
}

#[test]
fn review_by_owner_counts() {
    let w = owned("* @Owner\n");
    assert!(w.active(&["a.rs"]).is_empty());
    w.review("outsider", "approved");
    w.review("owner", "commented");
    assert!(w.active(&["a.rs"]).is_empty());
    w.review("owner", "approved");
    // A later comment takes nothing back.
    w.review("owner", "commented");
    assert_eq!(w.active(&["a.rs"]), [review_by("owner")]);
    assert!(w.active(&[]).is_empty(), "no file, nothing to override");
}

#[test]
fn review_by_author_ignored() {
    let w = owned("* @dev @owner\n");
    // GitHub refuses this review. It must not count even if one turns up.
    w.review("Dev", "approved");
    assert!(w.active(&["a.rs"]).is_empty());
}

#[test]
fn deleted_account_is_nobody() {
    let w = owned("* @ghost\n");
    w.gh.set_permission(REPO, "ghost", "write");
    w.review("ghost", "approved");
    assert!(w.active(&["a.rs"]).is_empty());
}

#[test]
fn review_on_older_commit_ignored() {
    let w = owned("* @owner\n");
    w.review("owner", "approved");
    assert_eq!(w.active(&["a.rs"]).len(), 1);
    w.commit("feat/x", &[("a.rs", "three")]);
    assert!(w.active(&["a.rs"]).is_empty());
    let nowhere = PullRequest {
        head_sha: String::new(),
        ..w.pull()
    };
    let files = ["a.rs".to_string()];
    assert!(active(&w.app, FULL, &nowhere, &files).unwrap().is_empty());
}

#[test]
fn later_changes_requested_cancels() {
    let w = owned("* @owner\n");
    w.review("owner", "approved");
    w.review("Owner", "changes_requested");
    assert!(w.active(&["a.rs"]).is_empty());
    // Not by the label either.
    w.label("owner");
    assert!(w.active(&["a.rs"]).is_empty());
    w.review("owner", "approved");
    assert!(!w.active(&["a.rs"]).is_empty());
}

#[test]
fn dismissed_review_ignored() {
    let w = owned("* @owner\n");
    w.review("owner", "approved");
    w.review("owner", "dismissed");
    assert!(w.active(&["a.rs"]).is_empty());
}

#[test]
fn label_by_owner_counts() {
    let w = owned("* @owner\n");
    w.label("Owner");
    assert_eq!(w.active(&["a.rs"]), [label_by("Owner")]);
}

#[test]
fn label_by_non_owner_ignored() {
    let w = owned("* @owner\n");
    w.label("outsider");
    assert!(w.active(&["a.rs"]).is_empty());
    // Another label by the owner says nothing.
    w.gh.label(REPO, w.pr, "owner", "bug");
    w.app.jobs.run_due(&w.app).unwrap();
    assert!(w.active(&["a.rs"]).is_empty());
}

#[test]
fn label_removed_is_inactive() {
    let w = owned("* @owner\n");
    w.label("owner");
    w.unlabel("owner");
    assert!(w.active(&["a.rs"]).is_empty());
}

#[test]
fn label_added_again_by_non_owner_is_inactive() {
    let w = owned("* @owner\n");
    w.label("owner");
    w.unlabel("owner");
    w.label("outsider");
    assert!(w.active(&["a.rs"]).is_empty());
    // The owner can still say yes in a review.
    w.review("owner", "approved");
    assert_eq!(w.active(&["a.rs"]), [review_by("owner")]);
}

#[test]
fn label_does_not_carry_to_new_head() {
    let w = owned("* @owner\n");
    w.label("owner");
    assert_eq!(w.active(&["a.rs"]).len(), 1);
    w.commit("feat/x", &[("a.rs", "three")]);
    w.gh.sync(REPO);
    w.app.jobs.run_due(&w.app).unwrap();
    assert!(w.active(&["a.rs"]).is_empty());
}

#[test]
fn label_by_author_ignored() {
    let w = owned("* @dev @owner\n");
    w.label("dev");
    assert!(w.active(&["a.rs"]).is_empty());
}

#[test]
fn team_owner_checked_by_membership() {
    let w = owned("* @Acme/web\n");
    w.gh.invite_team_member("acme", "web", "second");
    w.review("second", "approved");
    w.review("outsider", "approved");
    assert!(w.active(&["a.rs"]).is_empty());
    w.gh.add_team_member("acme", "web", "owner");
    w.review("owner", "approved");
    assert_eq!(w.active(&["a.rs"]), [review_by("owner")]);
}

/// As on GitHub: a member's own write access doesn't make the team an owner.
#[test]
fn a_team_owns_code_only_if_it_is_visible_and_can_write() {
    let w = owned("* @acme/web\n");
    w.gh.add_team_member("acme", "web", "owner");
    w.review("owner", "approved");
    for (secret, role) in [
        (false, ""),
        (false, "pull"),
        (false, "triage"),
        (true, "push"),
    ] {
        w.gh.set_team_access("acme", "web", secret, role);
        assert!(w.active(&["a.rs"]).is_empty(), "{secret} {role}");
    }
    for role in ["push", "maintain", "admin"] {
        w.gh.set_team_access("acme", "web", false, role);
        assert_eq!(w.active(&["a.rs"]), [review_by("owner")], "{role}");
    }
}

#[test]
fn unknown_or_foreign_team_ignored() {
    let w = owned("a.rs @acme/gone\nb.rs @other/web\n");
    w.gh.add_team_member("other", "web", "owner");
    w.review("owner", "approved");
    assert!(w.active(&["a.rs"]).is_empty());
    assert!(w.active(&["b.rs"]).is_empty());
}

#[test]
fn owner_without_write_access_ignored() {
    let w = owned("a.rs @owner\nb.rs @acme/web\n");
    w.gh.add_team_member("acme", "web", "owner");
    w.review("owner", "approved");
    for level in ["triage", "read", "none"] {
        w.gh.set_permission(REPO, "owner", level);
        assert!(w.active(&["a.rs"]).is_empty(), "{level}");
        assert!(w.active(&["b.rs"]).is_empty(), "{level}");
    }
    w.gh.set_permission(REPO, "owner", "write");
    assert_eq!(w.active(&["a.rs", "b.rs"]), [review_by("owner")]);
}

#[test]
fn two_files_need_both_owners() {
    let w = owned("a.rs @owner\nb.rs @second\n");
    w.review("owner", "approved");
    assert_eq!(w.active(&["a.rs"]).len(), 1);
    assert!(w.active(&["a.rs", "b.rs"]).is_empty());
    let why = w.missing(&["a.rs", "b.rs"]);
    assert!(
        why.contains("`b.rs` needs the approval of @second"),
        "{why}"
    );
    assert!(!why.contains("`a.rs`"), "{why}");
    w.label("second");
    assert_eq!(
        w.active(&["a.rs", "b.rs"]),
        [review_by("owner"), label_by("second")]
    );
    assert!(w.active(&["a.rs", "b.rs", "c.rs"]).is_empty());
    assert!(w.missing(&["c.rs"]).contains("no owner"));
}

#[test]
fn no_codeowners_means_no_override() {
    let w = world(&[]);
    w.review("owner", "approved");
    w.label("owner");
    assert!(w.active(&["a.rs"]).is_empty());
    let why = w.missing(&["a.rs"]);
    assert!(why.contains("Add `.github/CODEOWNERS` on `main`"), "{why}");
}

#[test]
fn github_down_is_an_error_and_a_refusal_is_not() {
    let w = owned("* @acme/web\n");
    w.gh.add_team_member("acme", "web", "owner");
    w.review("owner", "approved");
    let files = ["a.rs".to_string()];
    for at in ["CODEOWNERS", "reviews", "memberships", "collaborators"] {
        w.gh.fail_next(at, 502);
        let error = active(&w.app, FULL, &w.pull(), &files).unwrap_err();
        assert_eq!(
            error.downcast_ref(),
            Some(&GithubError::Unavailable),
            "{at}"
        );
        w.gh.fail_next(at, 403);
        let error = active(&w.app, FULL, &w.pull(), &files).unwrap_err();
        let limited = matches!(error.downcast_ref(), Some(GithubError::RateLimited { .. }));
        assert!(limited, "{at}: {error}");
        w.gh.fail_next(at, 422);
        assert!(w.active(&["a.rs"]).is_empty(), "{at}");
    }
    assert_eq!(w.active(&["a.rs"]), [review_by("owner")]);
}
