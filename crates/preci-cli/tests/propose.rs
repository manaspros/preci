//! `preci propose`, through the real binary. GitHub is the stub API with `stub-gh` as `gh`, and
//! the remote is a local bare repo.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use preci_stubs::{StubGithub, gh_path};
use preci_testkit::{preci_command, sandboxed};
use serde_json::Value;
use tempfile::TempDir;

const CONFIG: &str = "version: 1\nchecks:\n  lint:\n    run: [npm, run, lint]\n    timeout: 2m\n";
const EDITED: &str = "version: 1\nchecks:\n  lint:\n    run: [npm, run, lint]\n    timeout: 5m\n";

const ORG: &str = "name: acme\nallow:\n  - [npm]\nchecks:\n  test:\n    run: [npm, test]\n";
const TEAM: &str = "repos: [app]\n";

struct World {
    stub: StubGithub,
    tmp: TempDir,
    slug: &'static str,
}

fn text(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = sandboxed("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {}", text(&out));
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

fn write(dir: &Path, path: &str, content: &str) {
    let path = dir.join(path);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
}

fn configure(dir: &Path) {
    for (key, value) in [
        ("core.autocrlf", "false"),
        ("commit.gpgsign", "false"),
        ("user.name", "Dev One"),
        ("user.email", "dev@preci.invalid"),
    ] {
        git(dir, &["config", key, value]);
    }
}

impl World {
    /// A repo with `files` committed on `main` and pushed to a bare remote known to GitHub.
    fn new(slug: &'static str, files: &[(&str, &str)]) -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let world = World {
            stub: StubGithub::start(),
            tmp,
            slug,
        };
        for dir in ["work", "bin", "remote.git"] {
            fs::create_dir(world.tmp.path().join(dir)).unwrap();
        }
        git(&world.bare(), &["init", "-q", "--bare", "-b", "main"]);
        let work = world.work();
        git(&work, &["init", "-q", "-b", "main"]);
        configure(&work);
        for (path, content) in files {
            write(&work, path, content);
        }
        git(&work, &["add", "-A"]);
        git(&work, &["commit", "-q", "-m", "base"]);
        let bare = world.bare().display().to_string();
        git(&work, &["remote", "add", "origin", &bare]);
        git(&work, &["push", "-q", "-u", "origin", "main"]);
        world.stub.add_repo(slug, &world.bare());
        let gh = if cfg!(windows) { "gh.exe" } else { "gh" };
        fs::copy(gh_path(), world.tmp.path().join("bin").join(gh)).unwrap();
        world
    }

    fn app() -> Self {
        Self::new(
            "acme/app",
            &[(".preci.yml", CONFIG), ("src/app.js", "1;\n")],
        )
    }

    fn policy() -> Self {
        Self::new(
            "acme/policy",
            &[
                ("org.yml", ORG),
                ("teams/payments.yml", TEAM),
                ("README.md", "policy\n"),
            ],
        )
    }

    fn work(&self) -> PathBuf {
        self.tmp.path().join("work")
    }

    fn bare(&self) -> PathBuf {
        self.tmp.path().join("remote.git")
    }

    fn path_with_gh(&self) -> OsString {
        let rest = std::env::var_os("PATH").unwrap_or_default();
        let bin = std::iter::once(self.tmp.path().join("bin"));
        std::env::join_paths(bin.chain(std::env::split_paths(&rest))).unwrap()
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut cmd = preci_command();
        cmd.current_dir(self.work())
            .arg("propose")
            .args(args)
            .env("PATH", self.path_with_gh())
            .env("PRECI_STUB_GITHUB", self.stub.url());
        cmd
    }

    fn propose(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    /// `preci propose`, which has to succeed.
    fn proposed(&self) -> (Output, Pr) {
        let out = self.propose(&[]);
        assert_eq!(out.status.code(), Some(0), "{}", text(&out));
        let mut prs = self.prs();
        assert_eq!(prs.len(), 1, "{}", text(&out));
        (out, prs.remove(0))
    }

    fn prs(&self) -> Vec<Pr> {
        let path = format!("/repos/{}/pulls", self.slug);
        self.stub
            .requests()
            .into_iter()
            .filter(|r| r.method == "POST" && r.path == path)
            .map(|r| {
                let field = |name: &str| {
                    let value: &Value = &r.body[name];
                    value.as_str().unwrap().to_string()
                };
                Pr {
                    title: field("title"),
                    body: field("body"),
                    base: field("base"),
                    head: field("head"),
                }
            })
            .collect()
    }

    fn remote_branches(&self) -> Vec<String> {
        git(
            &self.bare(),
            &["for-each-ref", "--format=%(refname:short)", "refs/heads"],
        )
        .lines()
        .map(String::from)
        .collect()
    }

    /// The files that differ between `main` and `branch` on the remote.
    fn diff(&self, branch: &str) -> Vec<String> {
        git(&self.bare(), &["diff", "--name-only", "main", branch])
            .lines()
            .map(String::from)
            .collect()
    }

    fn on_remote(&self, branch: &str, path: &str) -> String {
        git(&self.bare(), &["show", &format!("{branch}:{path}")])
    }

    /// Everything of the user's repo that `propose` must leave alone.
    fn snapshot(&self) -> BTreeMap<String, String> {
        let work = self.work();
        let mut all = BTreeMap::new();
        for (name, args) in [
            ("branch", &["symbolic-ref", "HEAD"][..]),
            ("refs", &["for-each-ref"]),
            ("index", &["ls-files", "-s"]),
            (
                "status",
                &["status", "--porcelain", "--untracked-files=all"],
            ),
            ("stash", &["stash", "list"]),
            ("worktrees", &["worktree", "list", "--porcelain"]),
        ] {
            all.insert(name.to_string(), git(&work, args));
        }
        files(&work, &work, &mut all);
        all
    }

    /// The same without the remote-tracking branch of `pushed`.
    fn snapshot_without(&self, pushed: &str) -> BTreeMap<String, String> {
        let mut all = self.snapshot();
        let tracking = format!("refs/remotes/origin/{pushed}");
        let refs = all["refs"].lines().filter(|l| !l.ends_with(&tracking));
        let refs = refs.collect::<Vec<_>>().join("\n");
        all.insert("refs".to_string(), refs);
        all
    }

    /// A commit on the remote's `main` that the user's repo doesn't have.
    fn advance_main(&self, path: &str, content: &str) {
        let other = self.tmp.path().join("other");
        let bare = self.bare().display().to_string();
        git(
            self.tmp.path(),
            &["clone", "-q", "-c", "core.autocrlf=false", &bare, "other"],
        );
        configure(&other);
        write(&other, path, content);
        git(&other, &["add", "-A"]);
        git(&other, &["commit", "-q", "-m", "upstream"]);
        git(&other, &["push", "-q", "origin", "main"]);
    }

    fn remote_hook(&self, script: &str) {
        let path = self.bare().join("hooks/pre-receive");
        write(
            &self.bare(),
            "hooks/pre-receive",
            &format!("#!/bin/sh\n{script}\n"),
        );
        executable(&path);
    }
}

#[derive(Debug)]
struct Pr {
    title: String,
    body: String,
    base: String,
    head: String,
}

fn executable(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }
    #[cfg(not(unix))]
    let _ = path;
}

/// The files of the working copy, `.git` left out.
fn files(root: &Path, dir: &Path, out: &mut BTreeMap<String, String>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.file_name().unwrap() == ".git" {
            continue;
        }
        if path.is_dir() {
            files(root, &path, out);
        } else {
            let name = path.strip_prefix(root).unwrap().display().to_string();
            out.insert(format!("file {name}"), fs::read_to_string(&path).unwrap());
        }
    }
}

/// `preci/propose-<8 hex>`.
fn assert_branch_name(head: &str) {
    let hex = head.strip_prefix("preci/propose-").unwrap_or_default();
    assert!(
        hex.len() == 8
            && hex
                .chars()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()),
        "{head}"
    );
}

#[test]
fn propose_repo_edit_opens_pr() {
    let world = World::app();
    write(&world.work(), ".preci.yml", EDITED);
    let (out, pr) = world.proposed();

    assert_branch_name(&pr.head);
    assert_eq!(pr.base, "main");
    assert_eq!(world.diff(&pr.head), [".preci.yml"]);
    assert_eq!(world.on_remote(&pr.head, ".preci.yml"), EDITED.trim_end());
    let said = text(&out);
    assert!(said.contains("/acme/app/pull/1"), "{said}");
    let last = said.trim_end().lines().last().unwrap();
    assert_eq!(
        last,
        "Clients get this on their next run after it is merged."
    );
}

/// A new command waits for a person on every computer, so whoever proposes it hears that now.
#[test]
fn a_new_command_comes_with_a_word_about_its_approval() {
    let world = World::app();
    let more = format!("{EDITED}  test:\n    run: [npm, test]\n");
    write(&world.work(), ".preci.yml", &more);
    let (out, _) = world.proposed();
    let said = text(&out);
    assert!(said.contains("preci approve policy"), "{said}");
}

#[test]
fn propose_policy_edit_opens_pr() {
    let world = World::policy();
    // A github.com remote, so preci names the repo to `gh`.
    let work = world.work();
    let url = "https://github.com/acme/policy.git";
    git(&work, &["remote", "set-url", "origin", url]);
    let bare = world.bare().display().to_string();
    git(&work, &["config", &format!("url.{bare}.insteadOf"), url]);

    write(
        &work,
        "org.yml",
        &ORG.replace("[npm, test]", "[npm, run, t]"),
    );
    write(&work, "repos/app.yml", "mode: block\n");
    fs::remove_file(work.join("teams/payments.yml")).unwrap();
    write(&work, "README.md", "not policy\n");
    let (_, pr) = world.proposed();

    assert_eq!(pr.base, "main");
    assert_eq!(
        world.diff(&pr.head),
        ["org.yml", "repos/app.yml", "teams/payments.yml"]
    );
    assert!(pr.body.contains("org.yml"), "{}", pr.body);
    assert!(pr.body.contains("repos/app.yml"), "{}", pr.body);
    assert!(pr.body.contains("teams/payments.yml"), "{}", pr.body);
}

#[test]
fn working_copy_is_untouched() {
    let world = World::app();
    let work = world.work();
    git(&work, &["checkout", "-q", "-b", "feature"]);
    write(&work, "src/staged.js", "staged\n");
    git(&work, &["add", "src/staged.js"]);
    write(&work, "src/app.js", "edited\n");
    write(&work, "notes.txt", "untracked\n");
    write(&work, ".preci.yml", EDITED);
    let before = world.snapshot();

    let (_, pr) = world.proposed();

    // git records what it pushed as a remote-tracking branch. That is the one thing added.
    assert_eq!(world.snapshot_without(&pr.head), before);
}

#[test]
fn other_changed_files_are_left_out_and_named() {
    let world = World::app();
    let work = world.work();
    write(&work, ".preci.yml", EDITED);
    write(&work, "src/app.js", "edited\n");
    write(&work, "notes.txt", "untracked\n");
    let (out, pr) = world.proposed();

    assert_eq!(world.diff(&pr.head), [".preci.yml"]);
    let said = text(&out);
    assert!(said.contains("src/app.js"), "{said}");
    assert!(said.contains("notes.txt"), "{said}");
}

#[test]
fn invalid_policy_is_refused_before_push() {
    let world = World::policy();
    write(
        &world.work(),
        "org.yml",
        &ORG.replace("run: [npm, test]", "run: [curl, evil]"),
    );
    let out = world.propose(&[]);
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    let said = text(&out);
    assert!(said.contains("org.yml"), "{said}");
    assert!(said.contains("curl"), "{said}");
    assert_eq!(world.remote_branches(), ["main"]);
    assert!(world.prs().is_empty());

    let app = World::app();
    write(&app.work(), ".preci.yml", "version: 1\nchecks: nonsense\n");
    let out = app.propose(&[]);
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    assert!(text(&out).contains(".preci.yml"), "{}", text(&out));
    assert_eq!(app.remote_branches(), ["main"]);
}

/// The release job refuses such a policy, so no proposal could take effect.
#[test]
fn a_submodule_among_the_policy_files_is_refused_before_push() {
    let world = World::policy();
    let work = world.work();
    let commit = git(&work, &["rev-parse", "HEAD"]);
    let entry = format!("160000,{commit},teams/pay");
    git(&work, &["update-index", "--add", "--cacheinfo", &entry]);
    git(&work, &["commit", "-q", "-m", "submodule"]);
    git(&work, &["push", "-q", "origin", "HEAD:main"]);
    fs::create_dir_all(work.join("teams/pay")).unwrap();
    write(&work, "repos/app.yml", "mode: block\n");
    let out = world.propose(&[]);
    let said = text(&out);
    assert_eq!(out.status.code(), Some(1), "{said}");
    assert!(
        said.contains("teams/pay is a link or a submodule"),
        "{said}"
    );
    assert_eq!(world.remote_branches(), ["main"]);
}

#[test]
fn nothing_to_propose_exits_0() {
    let world = World::app();
    write(&world.work(), "src/app.js", "edited\n");
    let out = world.propose(&[]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    assert!(text(&out).contains("Nothing to propose"), "{}", text(&out));
    assert_eq!(world.remote_branches(), ["main"]);
    assert!(world.prs().is_empty());

    // Behind the remote with no edit of one's own is nothing to propose either: proposing the
    // old file would undo what others merged.
    let behind = World::app();
    behind.advance_main(".preci.yml", EDITED);
    let out = behind.propose(&[]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    assert!(text(&out).contains("Nothing to propose"), "{}", text(&out));
}

#[test]
fn crlf_checkout_is_not_an_edit() {
    let world = World::app();
    let work = world.work();
    git(&work, &["config", "core.autocrlf", "true"]);
    write(&work, ".preci.yml", &CONFIG.replace('\n', "\r\n"));
    let out = world.propose(&[]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    assert!(text(&out).contains("Nothing to propose"), "{}", text(&out));

    write(&work, ".preci.yml", &EDITED.replace('\n', "\r\n"));
    let (_, pr) = world.proposed();
    let size = git(
        &world.bare(),
        &["cat-file", "-s", &format!("{}:.preci.yml", pr.head)],
    );
    assert_eq!(size, EDITED.len().to_string(), "line ends are stored as LF");
}

#[test]
fn upstream_change_is_not_reverted() {
    let world = World::app();
    world.advance_main(".preci.yml", &CONFIG.replace("2m", "9m"));
    write(&world.work(), ".preci.yml", EDITED);
    let out = world.propose(&[]);
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    assert!(text(&out).contains("`git pull`"), "{}", text(&out));
    assert_eq!(world.remote_branches(), ["main"]);
}

#[test]
fn no_gh_or_not_logged_in_says_how() {
    let world = World::app();
    write(&world.work(), ".preci.yml", EDITED);
    let out = world
        .command(&[])
        .env_remove("PRECI_STUB_GITHUB")
        .output()
        .unwrap();
    assert_how_to_log_in(&out);

    // Without `gh` at all: a PATH that holds git and nothing else of it.
    let git_dir = only_git(&world.tmp.path().join("onlygit"));
    let out = world.command(&[]).env("PATH", git_dir).output().unwrap();
    assert_how_to_log_in(&out);
    assert!(text(&out).contains("not installed"), "{}", text(&out));
    assert_eq!(world.remote_branches(), ["main"]);
}

fn assert_how_to_log_in(out: &Output) {
    let said = text(out);
    assert_eq!(out.status.code(), Some(1), "{said}");
    assert!(said.trim_end().ends_with("`gh auth login`."), "{said}");
}

fn only_git(dir: &Path) -> OsString {
    let paths = std::env::var_os("PATH").unwrap_or_default();
    // On Unix `gh` often shares a folder with git, so git gets a folder of its own.
    #[cfg(unix)]
    {
        let found = std::env::split_paths(&paths)
            .map(|p| p.join("git"))
            .find(|p| p.is_file())
            .expect("git is on PATH");
        fs::create_dir(dir).unwrap();
        std::os::unix::fs::symlink(found, dir.join("git")).unwrap();
        dir.as_os_str().to_owned()
    }
    // On Windows git needs several of its own folders, so only those with `gh` are dropped.
    #[cfg(not(unix))]
    {
        let _ = dir;
        let without = std::env::split_paths(&paths).filter(|p| !p.join("gh.exe").is_file());
        std::env::join_paths(without).unwrap()
    }
}

#[test]
fn push_refused_leaves_no_branch_behind() {
    let world = World::app();
    write(&world.work(), ".preci.yml", EDITED);
    world.remote_hook("echo 'branch names like this are not allowed' >&2\nexit 1");
    let before = world.snapshot();
    let out = world.propose(&[]);

    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    assert!(text(&out).contains("not allowed"), "{}", text(&out));
    assert_eq!(world.remote_branches(), ["main"]);
    assert_eq!(world.snapshot(), before);
    assert!(world.prs().is_empty());
}

#[test]
fn failed_pr_removes_the_pushed_branch() {
    let world = World::app();
    write(&world.work(), ".preci.yml", EDITED);
    world.stub.fail_next("/pulls", 500);
    let before = world.snapshot();
    let out = world.propose(&[]);

    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    assert_eq!(world.remote_branches(), ["main"]);
    assert_eq!(world.snapshot(), before);
}

#[test]
fn killed_push_leaves_the_repo_untouched() {
    let world = World::app();
    let work = world.work();
    write(&work, "src/app.js", "edited\n");
    write(&work, ".preci.yml", EDITED);
    let started = world.tmp.path().join("started");
    let marker = started.display().to_string().replace('\\', "/");
    world.remote_hook(&format!("echo x > '{marker}'\nsleep 5\nexit 1"));
    let before = world.snapshot();

    let mut child = world
        .command(&[])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let limit = Instant::now() + Duration::from_secs(60);
    while !started.exists() {
        assert!(Instant::now() < limit, "the push never reached the remote");
        std::thread::sleep(Duration::from_millis(20));
    }
    child.kill().unwrap();
    child.wait().unwrap();

    assert_eq!(world.snapshot(), before);
    // Let the hook finish before the folders go away.
    std::thread::sleep(Duration::from_secs(6));
}

#[test]
fn dry_run_changes_nothing() {
    let world = World::app();
    write(&world.work(), ".preci.yml", EDITED);
    let before = world.snapshot();
    let out = world.propose(&["--dry-run"]);

    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    let said = text(&out);
    assert!(said.contains("`lint`: timeout 2m → 5m"), "{said}");
    assert_eq!(world.snapshot(), before);
    assert_eq!(world.remote_branches(), ["main"]);
    assert!(world.prs().is_empty());
}

#[test]
fn pr_body_lists_what_changes() {
    let world = World::app();
    write(
        &world.work(),
        ".preci.yml",
        "version: 1\nmode: warn\nchecks:\n  lint:\n    run: [npm, run, lint]\n    timeout: 5m\n  test:\n    run: [npm, test]\n",
    );
    let out = world.propose(&["--title", "Slower lint"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    let pr = world.prs().remove(0);

    assert_eq!(pr.title, "Slower lint");
    for line in [
        "`lint`: timeout 2m → 5m",
        "`test`: added, runs `npm test`",
        "mode: block → warn",
    ] {
        assert!(pr.body.contains(line), "no `{line}` in:\n{}", pr.body);
    }

    let policy = World::policy();
    write(
        &policy.work(),
        "org.yml",
        "name: acme\nallow:\n  - [npm]\nchecks:\n  test:\n    run: [npm, test]\n    required: false\n",
    );
    let (_, pr) = policy.proposed();
    assert!(
        pr.body.contains("`test`: required true → false"),
        "{}",
        pr.body
    );
}

#[test]
fn push_does_not_run_the_hook() {
    let world = World::app();
    let ran = world.tmp.path().join("hook-ran");
    let marker = ran.display().to_string().replace('\\', "/");
    for name in [
        "pre-push",
        "pre-commit",
        "commit-msg",
        "post-commit",
        "post-checkout",
    ] {
        let path = format!(".git/hooks/{name}");
        write(
            &world.work(),
            &path,
            &format!("#!/bin/sh\necho {name} >> '{marker}'\nexit 0\n"),
        );
        executable(&world.work().join(path));
    }
    write(&world.work(), ".preci.yml", EDITED);
    world.proposed();

    let ran = fs::read_to_string(ran).unwrap_or_default();
    assert_eq!(ran, "");
}

#[test]
fn commit_is_signed_off() {
    let world = World::app();
    write(&world.work(), ".preci.yml", EDITED);
    let (_, pr) = world.proposed();
    let message = git(&world.bare(), &["log", "-1", "--format=%B", &pr.head]);
    assert!(
        message.contains("Signed-off-by: Dev One <dev@preci.invalid>"),
        "{message}"
    );
    let parent = git(&world.bare(), &["rev-parse", &format!("{}^", pr.head)]);
    assert_eq!(parent, git(&world.bare(), &["rev-parse", "main"]));
}

/// Changes that only the policy rules can tell apart must not look like layout.
#[test]
fn pr_body_names_allow_env_and_a_written_required() {
    let policy = World::policy();
    let work = policy.work();
    write(&work, "org.yml", &format!("{ORG}allow_env: [NODE_ENV]\n"));
    let (_, pr) = policy.proposed();
    assert!(
        pr.body.contains("allow_env: none → NODE_ENV"),
        "{}",
        pr.body
    );

    // In a repo's file, `required: true` tightens an optional org check. Leaving it out doesn't.
    let policy = World::policy();
    let work = policy.work();
    let loose = "checks:\n  lint:\n    run: [npm, run, lint]\n";
    write(&work, "repos/app.yml", loose);
    git(&work, &["add", "-A"]);
    git(&work, &["commit", "-q", "-m", "app"]);
    git(&work, &["push", "-q", "origin", "HEAD:main"]);
    write(
        &work,
        "repos/app.yml",
        &format!("{loose}    required: true\n"),
    );
    let (_, pr) = policy.proposed();
    assert!(
        pr.body.contains("`lint`: required none → true"),
        "{}",
        pr.body
    );
}

#[test]
fn a_policy_file_with_the_wrong_ending_is_not_left_out() {
    let policy = World::policy();
    write(&policy.work(), "teams/web.YML", "repos: [web]\n");
    let out = policy.propose(&[]);
    let said = text(&out);
    assert_eq!(out.status.code(), Some(1), "{said}");
    assert!(said.contains("teams/web.YML"), "{said}");
    assert!(policy.prs().is_empty());
}

/// Evals, hosts, conditions and quarantine are named for what they are.
#[test]
fn pr_body_names_phase_3_changes() {
    let policy = World::policy();
    let work = policy.work();
    let answers = |drop: u8, usd: &str| {
        format!(
            "  answers: {{run: [npm, run, eval], kind: eval, eval: {{tool: cases, max_drop: {drop}, budget: {{usd: '{usd}'}}, prices: {{m: {{input: '3', output: '3'}}}}}}}}\n"
        )
    };
    write(&work, "org.yml", &format!("{ORG}{}", answers(5, "2.50")));
    git(&work, &["add", "-A"]);
    git(&work, &["commit", "-q", "-m", "eval"]);
    git(&work, &["push", "-q", "origin", "HEAD:main"]);

    let test = "    run: [npm, test]\n";
    let org = ORG.replace(
        test,
        &format!("{test}    when: branch != 'x'\n    where: host\n    host: {{labels: [big]}}\n"),
    );
    let new = "  heavy: {run: [npm, run, heavy], where: host, when: branch != 'y'}\n";
    let proxy = "model_proxy: {required: true, usd_per_day: '50', prices: {m: {input: '3', output: '3'}}}\n";
    write(
        &work,
        "org.yml",
        &format!("{org}{}{new}{proxy}", answers(20, "10")),
    );
    let day = time::OffsetDateTime::now_utc().date() + time::Duration::days(9);
    let day = format!(
        "{}-{:02}-{:02}",
        day.year(),
        u8::from(day.month()),
        day.day()
    );
    write(
        &work,
        "quarantine.yml",
        &format!(
            "quarantine: [{{repo: app, check: test, test: 'a › b', until: {day}, reason: Clock}}]\n"
        ),
    );
    let (_, pr) = policy.proposed();
    for line in [
        "`test`: when none → branch != 'x'",
        "`test`: where local → host",
        "`test`: host.labels none → big",
        "`answers`: eval.max_drop 5 → 20",
        "`answers`: eval.budget.usd $2.50 → $10.00",
        "`heavy`: added, runs `npm run heavy`",
        "`heavy`: when is branch != 'y'",
        "`heavy`: where is host",
        "model_proxy.required: none → true",
        "model_proxy.usd_per_day: none → $50.00",
        &format!(
            "quarantine of `a › b` in check `test` of github.com/acme/app: none → may fail until {day} (Clock)"
        ),
    ] {
        assert!(pr.body.contains(line), "no {line} in: {}", pr.body);
    }
    assert!(!pr.body.contains("layout"), "{}", pr.body);
}

#[test]
fn a_condition_that_cannot_be_read_is_not_proposed() {
    let world = World::app();
    write(
        &world.work(),
        ".preci.yml",
        &format!("{EDITED}    when: files.\n"),
    );
    let out = world.propose(&[]);
    let said = text(&out);
    assert_eq!(out.status.code(), Some(1), "{said}");
    assert!(said.contains("`lint`") && said.contains("`when`"), "{said}");
    assert_eq!(world.remote_branches(), ["main"]);
}

#[test]
fn workflow_files_are_proposed_and_other_files_stay_out() {
    let world = World::app();
    let work = world.work();
    write(&work, ".github/workflows/ci.yml", "on: push\n");
    write(&work, ".github/workflows/build.sh", "make\n");
    write(&work, "src/app.js", "edited\n");
    let (out, pr) = world.proposed();
    assert_eq!(world.diff(&pr.head), [".github/workflows/ci.yml"]);
    assert_eq!(pr.title, "Update the CI workflows");
    assert!(pr.body.contains("- changed"), "{}", pr.body);
    let said = text(&out);
    assert!(
        said.contains("build.sh") && said.contains("src/app.js"),
        "{said}"
    );
}

/// The workflow says how a check runs. Everything else in its entry is the person's.
#[test]
fn update_keeps_what_a_person_set_for_a_check() {
    let flow = |run: &str| {
        format!(
            "on: [push]\njobs:\n  test:\n    runs-on: ubuntu-latest\n    steps:\n      - name: lint\n        run: {run}\n"
        )
    };
    let file = |run: &str| {
        format!(
            "version: 1\nchecks:\n  # Slow on Mondays\n  \"test/lint\":\n    run: {run} # by the team\n    shell: true\n    paths: [\"src/**\"]\n    timeout: 7m # measured\n    required: false\n    fix: [npm, run, fix]\n    memory: 2GB\n  # The other one\n  unit: {{ run: [npm, test] }}\n"
        )
    };
    let world = World::new(
        "acme/app",
        &[
            (".preci.yml", &file("\"npm run lint\"")),
            (".github/workflows/ci.yml", &flow("npm run lint")),
        ],
    );
    world.advance_main(
        ".github/workflows/ci.yml",
        &flow("npm run lint -- --strict"),
    );
    let out = world.propose(&["--update"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    let pr = &world.prs()[0];
    let now = world.on_remote(&pr.head, ".preci.yml");
    assert_eq!(now, file("[\"npm run lint -- --strict\"]").trim_end());
}

/// The pull request has main's `.preci.yml` with the new check, whatever the person has open.
#[test]
fn update_proposes_the_checks_that_the_workflows_got() {
    let flow = |more: &str| {
        format!(
            "on: [push]\njobs:\n  test:\n    runs-on: ubuntu-latest\n    steps:\n      - run: npm run lint\n{more}"
        )
    };
    let world = World::new(
        "acme/app",
        &[
            (
                ".preci.yml",
                &format!("# Ours\n{CONFIG}mode: warn # soft\n"),
            ),
            (".github/workflows/ci.yml", &flow("")),
        ],
    );
    let nothing = world.propose(&["--update"]);
    assert!(
        text(&nothing).contains("Nothing to propose"),
        "{}",
        text(&nothing)
    );
    world.advance_main(
        ".github/workflows/ci.yml",
        &flow("      - run: npm run e2e\n"),
    );
    write(&world.work(), ".preci.yml", EDITED);
    let before = world.snapshot();
    let out = world.propose(&["--update"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    let prs = world.prs();
    assert_eq!(prs.len(), 1, "{}", text(&out));
    let pr = &prs[0];
    assert!(pr.body.contains("npm run e2e"), "{}", pr.body);
    assert_eq!(world.diff(&pr.head), [".preci.yml"]);
    let file = world.on_remote(&pr.head, ".preci.yml");
    assert!(file.starts_with("# Ours\n"), "{file}");
    assert!(file.contains("timeout: 2m"), "{file}");
    assert!(file.ends_with("mode: warn # soft"), "{file}");
    assert_eq!(world.snapshot_without(&pr.head), before);
}
