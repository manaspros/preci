//! What `.preci.yml` and a git server can name stays inside the repo: files that preci writes or
//! deletes, and refs that it hands to git.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Output;

use preci_testkit::{fake_tool_path, preci_command, sandboxed};
use tempfile::TempDir;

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
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {}", text(&out));
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

fn tool() -> String {
    format!("\"{}\"", fake_tool_path().display()).replace('\\', "/")
}

/// A repo in `repo/` of a temp folder, so that there is an outside to lead to.
struct World {
    tmp: TempDir,
}

impl World {
    fn new() -> World {
        let tmp = tempfile::tempdir().unwrap();
        let world = World { tmp };
        fs::create_dir(world.repo()).unwrap();
        git(&world.repo(), &["init", "-q", "-b", "main"]);
        git(&world.repo(), &["config", "core.autocrlf", "false"]);
        world
    }

    fn repo(&self) -> PathBuf {
        self.tmp.path().join("repo")
    }

    fn write(&self, path: &str, content: &str) {
        let path = self.repo().join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }

    /// Commit a `.preci.yml` with one passing check that has `more`.
    fn check(&self, more: &str) {
        let yml = format!(
            "version: 1\nchecks:\n  unit:\n    run: [{}, --exit, \"0\"]\n{more}",
            tool()
        );
        self.write(".preci.yml", &yml);
        git(&self.repo(), &["add", "-A"]);
        git(&self.repo(), &["commit", "-q", "-m", "base"]);
    }

    fn run(&self) -> (Option<i32>, String) {
        let mut cmd = preci_command();
        let out = cmd.current_dir(self.repo()).arg("run").output().unwrap();
        (out.status.code(), text(&out))
    }

    /// A file next to the repo, which nothing in the repo may touch.
    fn outside(&self) -> PathBuf {
        let file = self.tmp.path().join("home/id_key");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, "secret\n").unwrap();
        file
    }
}

#[track_caller]
fn refused(said: &str, code: Option<i32>, parts: &[&str]) {
    assert_ne!(code, Some(0), "{said}");
    for part in parts {
        assert!(said.contains(part), "no `{part}` in: {said}");
    }
}

fn report(path: &str) -> String {
    format!("    report: {{ format: junit, path: '{path}' }}\n")
}

fn kept(file: &Path) {
    assert_eq!(fs::read_to_string(file).unwrap(), "secret\n", "{file:?}");
}

#[test]
fn a_report_path_above_the_repo_deletes_nothing() {
    let world = World::new();
    let file = world.outside();
    world.check(&report("../home/id_key"));
    let (code, said) = world.run();
    kept(&file);
    refused(
        &said,
        code,
        &[".preci.yml", "report.path", "../home/id_key"],
    );
}

#[test]
fn an_absolute_report_path_empties_nothing() {
    let world = World::new();
    let file = world.outside();
    let path = file.display().to_string().replace('\\', "/");
    world.check(&report(&path).replace("junit", "go-test-json"));
    let (code, said) = world.run();
    kept(&file);
    refused(&said, code, &[".preci.yml", "report.path"]);
}

#[test]
fn a_working_folder_outside_the_repo_is_refused() {
    let world = World::new();
    let file = world.outside();
    world.check(&format!("    cwd: ../home\n{}", report("id_key")));
    let (code, said) = world.run();
    kept(&file);
    refused(&said, code, &[".preci.yml", "cwd", "../home"]);
}

/// A folder of the repo that is a junction or a link to a folder outside.
#[test]
fn a_report_path_through_a_link_that_leaves_the_repo_deletes_nothing() {
    let world = World::new();
    let file = world.outside();
    let target = file.parent().unwrap();
    let link = world.repo().join("out");
    world.check(&report("out/id_key"));
    #[cfg(windows)]
    {
        let made = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&link)
            .arg(target)
            .output()
            .unwrap();
        assert!(made.status.success(), "{}", text(&made));
    }
    #[cfg(unix)]
    std::os::unix::fs::symlink(target, &link).unwrap();
    let (code, said) = world.run();
    kept(&file);
    refused(&said, code, &["report.path", "out/id_key", "link"]);
}

#[test]
fn a_report_path_that_git_tracks_is_not_deleted() {
    for format in ["junit", "go-test-json"] {
        let world = World::new();
        world.write("src/keep.txt", "secret\n");
        world.check(&report("src/keep.txt").replace("junit", format));
        let (code, said) = world.run();
        kept(&world.repo().join("src/keep.txt"));
        refused(&said, code, &["report.path", "src/keep.txt", "git tracks"]);
    }
}

/// A replacement ref of this clone must not change what the base branch's `.preci.yml` says.
#[test]
fn a_replacement_ref_does_not_change_the_checks_of_the_base_branch() {
    let world = World::new();
    world.check("");
    let marker = world.tmp.path().join("ran");
    let other = format!(
        "version: 1\nchecks:\n  unit:\n    run: [{}, --touch-file, \"{}\"]\n",
        tool(),
        marker.display().to_string().replace('\\', "/")
    );
    let spare = world.tmp.path().join("other.yml");
    fs::write(&spare, other).unwrap();
    let repo = world.repo();
    let spare = spare.display().to_string();
    let new = git(&repo, &["hash-object", "-w", &spare]);
    let old = git(&repo, &["rev-parse", "HEAD:.preci.yml"]);
    git(&repo, &["replace", &old, &new]);
    // Deleted here, so the base branch's file counts.
    fs::remove_file(repo.join(".preci.yml")).unwrap();
    let (_, said) = world.run();
    assert!(!marker.exists(), "{said}");
}

/// A bare remote whose server names `target` as the default branch, which is really `q`. The clone
/// in `work` has a branch `victim` that `q` is ahead of.
struct Server {
    tmp: TempDir,
}

impl Server {
    fn new() -> Server {
        let tmp = tempfile::tempdir().unwrap();
        let server = Server { tmp };
        for dir in ["work", "remote.git"] {
            fs::create_dir(server.tmp.path().join(dir)).unwrap();
        }
        let (work, bare) = (server.work(), server.bare());
        git(&bare, &["init", "-q", "--bare", "-b", "main"]);
        git(&work, &["init", "-q", "-b", "main"]);
        git(&work, &["config", "core.autocrlf", "false"]);
        git(&work, &["config", "user.name", "t"]);
        git(&work, &["config", "user.email", "t@example.com"]);
        fs::write(work.join(".preci.yml"), server.config("2m")).unwrap();
        git(&work, &["add", "-A"]);
        git(&work, &["commit", "-q", "-m", "base"]);
        let address = bare.display().to_string().replace('\\', "/");
        git(&work, &["remote", "add", "origin", &address]);
        git(&work, &["push", "-q", "-u", "origin", "main"]);
        git(&work, &["branch", "victim"]);
        // A commit that only the server has.
        git(&work, &["commit", "-q", "--allow-empty", "-m", "theirs"]);
        git(&work, &["push", "-q", "origin", "HEAD:refs/heads/q"]);
        git(&work, &["reset", "-q", "--hard", "HEAD~1"]);
        git(&work, &["update-ref", "-d", "refs/remotes/origin/q"]);
        git(&work, &["reflog", "expire", "--expire=now", "--all"]);
        git(&work, &["gc", "-q", "--prune=now"]);
        git(&bare, &["symbolic-ref", "HEAD", "refs/heads/q"]);
        server
    }

    fn config(&self, timeout: &str) -> String {
        format!(
            "version: 1\nchecks:\n  unit:\n    run: [{}]\n    timeout: {timeout}\n",
            tool()
        )
    }

    fn work(&self) -> PathBuf {
        self.tmp.path().join("work")
    }

    fn bare(&self) -> PathBuf {
        self.tmp.path().join("remote.git")
    }

    /// From now on the server calls its default branch `name`.
    fn calls_its_branch(&self, name: &str) {
        let proxy = format!("{} --upload-pack-head '{name}'", tool());
        git(
            &self.work(),
            &["config", "remote.origin.uploadpack", &proxy],
        );
    }

    fn propose(&self) -> String {
        fs::write(self.work().join(".preci.yml"), self.config("5m")).unwrap();
        let mut cmd = preci_command();
        let out = cmd
            .current_dir(self.work())
            .arg("propose")
            .output()
            .unwrap();
        text(&out)
    }
}

#[test]
fn a_branch_name_from_the_server_moves_no_local_branch() {
    let server = Server::new();
    let before = git(&server.work(), &["rev-parse", "victim"]);
    server.calls_its_branch("refs/heads/q:refs/heads/victim");
    let said = server.propose();
    assert_eq!(
        git(&server.work(), &["rev-parse", "victim"]),
        before,
        "{said}"
    );
    assert!(said.contains("default branch"), "{said}");
}

#[test]
fn a_branch_name_from_the_server_writes_no_replacement_ref() {
    let server = Server::new();
    let head = git(&server.work(), &["rev-parse", "HEAD"]);
    server.calls_its_branch(&format!("refs/heads/q:refs/replace/{head}"));
    let said = server.propose();
    let refs = git(&server.work(), &["for-each-ref", "refs/replace"]);
    assert_eq!(refs, "", "{said}");
}
