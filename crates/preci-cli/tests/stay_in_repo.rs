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

/// The check ran and passed, and one line says what to change.
#[track_caller]
fn left_alone(said: &str, code: Option<i32>, parts: &[&str]) {
    assert_eq!(code, Some(0), "{said}");
    let line = said.lines().find(|l| l.contains("report.path"));
    let line = line.unwrap_or_else(|| panic!("nothing about `report.path`: {said}"));
    for part in parts {
        assert!(line.contains(part), "no `{part}` in: {line}");
    }
}

fn report(path: &str) -> String {
    format!("    report: {{ format: junit, path: '{path}' }}\n")
}

fn kept(file: &Path) {
    assert_eq!(fs::read_to_string(file).unwrap(), "secret\n", "{file:?}");
}

/// A folder of the repo that leads to `target`.
fn link(link: &Path, target: &Path) {
    #[cfg(windows)]
    {
        let made = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .output()
            .unwrap();
        assert!(made.status.success(), "{}", preci_testkit::told(&made));
    }
    #[cfg(unix)]
    std::os::unix::fs::symlink(target, link).unwrap();
}

#[test]
fn a_report_path_above_the_repo_deletes_nothing() {
    let world = World::new();
    let file = world.outside();
    world.check(&report("../home/id_key"));
    let (code, said) = world.run();
    kept(&file);
    left_alone(&said, code, &[".preci.yml", "../home/id_key", "leads out"]);
}

#[test]
fn an_absolute_report_path_empties_nothing() {
    let world = World::new();
    let file = world.outside();
    let path = file.display().to_string().replace('\\', "/");
    world.check(&report(&path).replace("junit", "go-test-json"));
    let (code, said) = world.run();
    kept(&file);
    left_alone(&said, code, &[".preci.yml"]);
}

/// The command and its folder are what a person approved, and preci writes nothing there.
#[test]
fn a_check_may_work_in_a_folder_outside_the_repo() {
    let world = World::new();
    let file = world.outside();
    world.check("    cwd: ../home\n");
    let (code, said) = world.run();
    kept(&file);
    assert_eq!(code, Some(0), "{said}");
}

#[test]
fn a_report_path_through_a_link_that_leaves_the_repo_deletes_nothing() {
    let world = World::new();
    let file = world.outside();
    world.check(&report("out/id_key"));
    link(&world.repo().join("out"), file.parent().unwrap());
    let (code, said) = world.run();
    kept(&file);
    left_alone(&said, code, &["out/id_key", "link"]);
}

/// The link is made after preci looked at the path, by the check itself.
#[test]
fn a_link_that_the_check_makes_is_not_written_through() {
    let world = World::new();
    let file = world.outside();
    let target = file.parent().unwrap().display().to_string();
    let target = match cfg!(windows) {
        true => target.replace('/', "\\"),
        false => target,
    };
    let run = match cfg!(windows) {
        true => format!("[cmd, /C, mklink, /J, out, '{target}']"),
        false => format!("[ln, -s, '{target}', out]"),
    };
    let yml = format!(
        "version: 1\nchecks:\n  unit:\n    run: {run}\n    report: {{ format: go-test-json, path: out/id_key }}\n"
    );
    world.write(".preci.yml", &yml);
    git(&world.repo(), &["add", "-A"]);
    git(&world.repo(), &["commit", "-q", "-m", "base"]);
    let (_, said) = world.run();
    assert!(world.repo().join("out").exists(), "{said}");
    kept(&file);
}

#[test]
fn a_report_path_that_git_tracks_is_not_deleted() {
    for format in ["junit", "go-test-json"] {
        let world = World::new();
        world.write("src/keep.txt", "secret\n");
        world.check(&report("src/keep.txt").replace("junit", format));
        let (code, said) = world.run();
        kept(&world.repo().join("src/keep.txt"));
        assert_eq!(code, Some(0), "{said}");
    }
}

/// git passes this variable on to its hooks after `git --literal-pathspecs`.
#[test]
fn a_tracked_report_is_kept_when_git_reads_pathspecs_literally() {
    for name in ["GIT_LITERAL_PATHSPECS", "GIT_NOGLOB_PATHSPECS"] {
        let world = World::new();
        world.write("src/keep.txt", "secret\n");
        world.check(&report("src/keep.txt"));
        let mut cmd = preci_command();
        cmd.current_dir(world.repo()).arg("run").env(name, "1");
        let out = cmd.output().unwrap();
        kept(&world.repo().join("src/keep.txt"));
        assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    }
}

#[test]
fn a_git_folder_with_another_name_is_git_s_own_folder() {
    let world = World::new();
    git(&world.repo(), &["init", "-q", "--separate-git-dir=gd"]);
    let config = world.repo().join("gd/config");
    let before = fs::read_to_string(&config).unwrap();
    world.write(".gitignore", "gd\n");
    world.check(&report("gd/config"));
    let (code, said) = world.run();
    assert_eq!(fs::read_to_string(&config).ok(), Some(before), "{said}");
    left_alone(&said, code, &["gd/config", "git's own folder"]);
}

#[test]
fn a_report_that_preci_may_not_delete_is_not_read_either() {
    let world = World::new();
    world.write(
        "out.xml",
        "<testsuite tests=\"1\" failures=\"1\"><testcase name=\"from_long_ago\"><failure message=\"old\"/></testcase></testsuite>\n",
    );
    let yml = format!(
        "version: 1\nchecks:\n  unit:\n    run: [{}, --exit, \"1\"]\n{}",
        tool(),
        report("out.xml")
    );
    world.write(".preci.yml", &yml);
    git(&world.repo(), &["add", "-A"]);
    git(&world.repo(), &["commit", "-q", "-m", "base"]);
    let (_, said) = world.run();
    assert!(!said.contains("from_long_ago"), "{said}");
}

/// preci would write go's report itself, so at a named path it writes nothing and reads the output.
#[test]
fn go_tests_are_read_from_the_output_and_nothing_is_written_at_a_named_path() {
    let world = World::new();
    world.write("src/keep.txt", "secret\n");
    world.write(
        "go.jsonl",
        "{\"Action\":\"run\",\"Package\":\"p\",\"Test\":\"TestOdd\"}\n{\"Action\":\"fail\",\"Package\":\"p\",\"Test\":\"TestOdd\",\"Elapsed\":0}\n",
    );
    let yml = format!(
        "version: 1\nchecks:\n  unit:\n    run: [{}, --stdout-file, go.jsonl, --exit, \"1\"]\n    report: {{ format: go-test-json, path: src/keep.txt }}\n",
        tool()
    );
    world.write(".preci.yml", &yml);
    git(&world.repo(), &["add", "-A"]);
    git(&world.repo(), &["commit", "-q", "-m", "base"]);
    let (code, said) = world.run();
    kept(&world.repo().join("src/keep.txt"));
    assert_eq!(code, Some(1), "{said}");
    assert!(
        said.contains("p.TestOdd") || said.contains("TestOdd"),
        "{said}"
    );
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

/// A person in a terminal reads the human view, which shows other lines than an agent's.
#[test]
fn a_person_is_told_about_a_report_that_is_left_alone() {
    let world = World::new();
    let file = world.outside();
    world.check(&report("../home/id_key"));
    let mut cmd = preci_command();
    let out = cmd
        .current_dir(world.repo())
        .arg("run")
        .env("PRECI_HUMAN", "1");
    let out = out.output().unwrap();
    let said = text(&out);
    kept(&file);
    left_alone(&said, out.status.code(), &["../home/id_key", "leads out"]);
}

/// A report with one failing test, `name`.
fn junit(name: &str) -> String {
    format!(
        "<testsuite tests=\"1\" failures=\"1\"><testcase name=\"{name}\"><failure message=\"m\"/></testcase></testsuite>\n"
    )
}

impl World {
    /// Commit a `.preci.yml` whose one check is the fake tool with `args`, and has `more`.
    fn tool_check(&self, args: &str, more: &str) {
        let yml = format!(
            "version: 1\nchecks:\n  unit:\n    run: [{}, {args}]\n{more}",
            tool()
        );
        self.write(".preci.yml", &yml);
        git(&self.repo(), &["add", "-A"]);
        git(&self.repo(), &["commit", "-q", "-m", "base"]);
    }

    fn read(&self, path: &str) -> Option<String> {
        fs::read_to_string(self.repo().join(path)).ok()
    }
}

/// The reviewer's inputs: files that a person wrote, which git can't bring back.
#[test]
fn a_named_file_of_a_person_is_still_there_with_the_same_content() {
    for format in ["junit", "go-test-json"] {
        for (path, ignored) in [(".env", true), ("notes.txt", false)] {
            let world = World::new();
            if ignored {
                world.write(".gitignore", ".env\n");
            }
            world.check(&report(path).replace("junit", format));
            world.write(path, "secret\n");
            let (code, said) = world.run();
            assert_eq!(code, Some(0), "{said}");
            assert_eq!(world.read(path).as_deref(), Some("secret\n"), "{said}");
        }
        let world = World::new();
        world.write("kept.txt", "secret\n");
        world.check(&report("kept.txt").replace("junit", format));
        git(&world.repo(), &["rm", "-q", "--cached", "kept.txt"]);
        let (_, said) = world.run();
        assert_eq!(
            world.read("kept.txt").as_deref(),
            Some("secret\n"),
            "{said}"
        );
    }
}

#[test]
fn a_tracked_file_behind_a_folder_with_its_own_git_is_kept() {
    let world = World::new();
    world.write("sub/keep.txt", "secret\n");
    world.check(&report("sub/keep.txt"));
    git(&world.repo().join("sub"), &["init", "-q"]);
    let (_, said) = world.run();
    assert_eq!(
        world.read("sub/keep.txt").as_deref(),
        Some("secret\n"),
        "{said}"
    );
}

#[test]
fn other_git_folders_inside_the_repo_are_neither_read_nor_changed() {
    let world = World::new();
    world.write(".gitignore", "mirror.git\nnested\nngd\n");
    world.check("");
    git(&world.repo(), &["clone", "-q", "--bare", ".", "mirror.git"]);
    git(
        &world.repo(),
        &["init", "-q", "--separate-git-dir=ngd", "nested"],
    );
    for path in ["mirror.git/config", "ngd/config"] {
        let before = world.read(path);
        world.check(&report(path));
        let (code, said) = world.run();
        assert_eq!(world.read(path), before, "{said}");
        left_alone(&said, code, &[path, "git's own folder"]);
    }
}

#[test]
fn a_report_that_the_check_writes_is_read() {
    let write = "--write-file, out.xml, --from, seed.xml, --exit, \"1\"";
    for (before, tracked) in [
        (None, false),
        (Some(junit("from_long_ago")), false),
        // Written again with the same content: it is this run's all the same.
        (Some(junit("fresh_fail")), false),
        (Some(junit("from_long_ago")), true),
    ] {
        let world = World::new();
        world.write("seed.xml", &junit("fresh_fail"));
        if let Some(before) = &before {
            world.write("out.xml", before);
        }
        if !tracked {
            world.write(".gitignore", "out.xml\n");
        }
        world.tool_check(write, &report("out.xml"));
        let (_, said) = world.run();
        assert!(said.contains("fresh_fail"), "tracked {tracked}: {said}");
    }
}

/// A test count that the base branch has and this run doesn't is not passed over.
#[test]
fn tests_that_are_not_counted_any_more_are_flagged() {
    let world = World::new();
    world.write(
        "seed.xml",
        &junit("a").replace("<failure message=\"m\"/>", ""),
    );
    world.write(".gitignore", "out.xml\n");
    let write = "--write-file, out.xml, --from, seed.xml";
    world.tool_check(write, &format!("    kind: test\n{}", report("out.xml")));
    let (code, said) = world.run();
    assert_eq!(code, Some(0), "{said}");
    git(&world.repo(), &["switch", "-q", "-c", "work"]);
    world.tool_check(
        "--exit, \"0\"",
        &format!("    kind: test\n{}", report("out.xml")),
    );
    let (code, said) = world.run();
    assert_ne!(code, Some(0), "{said}");
    assert!(said.contains("weren't counted"), "{said}");
}

#[test]
fn a_path_can_not_put_lines_of_its_own_into_the_report() {
    let world = World::new();
    world.check("    report: { format: junit, path: \"../x\\e[2K\" }\n");
    let (_, said) = world.run();
    assert!(said.contains("report.path"), "{said}");
    assert!(!said.contains('\u{1b}'), "{said:?}");
}

/// Advice that would be refused again is none.
#[test]
fn no_path_is_advised_to_a_check_that_works_outside_the_repo() {
    let world = World::new();
    world.outside();
    world.check(&format!("    cwd: ../home\n{}", report("unit.xml")));
    let (code, said) = world.run();
    left_alone(&said, code, &["unit.xml"]);
    assert!(!said.contains("Use `path:"), "{said}");
}

#[test]
fn no_folder_is_made_inside_git_s_folder() {
    let world = World::new();
    world.check("    cwd: .git\n");
    let (_, said) = world.run();
    assert!(!world.repo().join(".git/.preci").exists(), "{said}");
}

/// The path is fine when preci looks first, and leaves the repo while the check runs.
#[test]
fn a_report_that_can_not_be_read_after_the_check_is_said() {
    let world = World::new();
    let file = world.outside();
    let target = file.parent().unwrap().display().to_string();
    // The report's own name: preci makes the folders above it before the check.
    let run = match cfg!(windows) {
        true => format!(
            "[cmd, /C, mklink, /J, out, '{}']",
            target.replace('/', "\\")
        ),
        false => format!("[ln, -s, '{target}', out]"),
    };
    let yml = format!(
        "version: 1\nchecks:\n  unit:\n    run: {run}\n{}",
        report("out")
    );
    world.write(".preci.yml", &yml);
    git(&world.repo(), &["add", "-A"]);
    git(&world.repo(), &["commit", "-q", "-m", "base"]);
    let (code, said) = world.run();
    kept(&file);
    left_alone(&said, code, &["report.path: out", "link"]);
}

/// A bad path on the base branch holds nobody's push, so the repair can be sent.
#[test]
fn a_push_goes_through_while_the_base_branch_has_a_bad_path() {
    let world = World::new();
    world.check(&report("../home/id_key"));
    let bare = world.tmp.path().join("remote.git");
    fs::create_dir(&bare).unwrap();
    git(&bare, &["init", "-q", "--bare", "-b", "main"]);
    let address = bare.display().to_string().replace('\\', "/");
    git(&world.repo(), &["remote", "add", "origin", &address]);
    git(&world.repo(), &["push", "-q", "-u", "origin", "main"]);
    let mut add = preci_command();
    let added = add.current_dir(world.repo()).args(["add", "git-hook"]);
    let added = added.output().unwrap();
    assert!(added.status.success(), "{}", preci_testkit::told(&added));
    git(&world.repo(), &["switch", "-q", "-c", "work"]);
    world.write("code.txt", "x\n");
    git(&world.repo(), &["add", "-A"]);
    git(&world.repo(), &["commit", "-q", "-m", "code"]);
    git(&world.repo(), &["push", "-q", "origin", "work"]);
}

/// A test check that writes its report unless there is a file `skip`, as a build tool does that
/// finds nothing to do. The base branch ran it and counted one test.
impl World {
    fn skipping_tool(path: &str) -> World {
        let world = World::new();
        world.write(
            "seed.xml",
            &junit("a").replace("<failure message=\"m\"/>", ""),
        );
        world.write(".gitignore", "out\nskip\n");
        let folder = path.rsplit_once('/').map_or(".", |(folder, _)| folder);
        let yml = format!(
            "version: 1\nchecks:\n  unit:\n    run: [sh, -c, '[ -f skip ] || {{ mkdir -p {folder}; cp seed.xml {path}; }}']\n    kind: test\n{}",
            report(path)
        );
        world.write(".preci.yml", &yml);
        git(&world.repo(), &["add", "-A"]);
        git(&world.repo(), &["commit", "-q", "-m", "base"]);
        let (code, said) = world.run();
        assert_eq!(code, Some(0), "{said}");
        git(&world.repo(), &["switch", "-q", "-c", "work"]);
        world.write("README.md", "more\n");
        git(&world.repo(), &["add", "-A"]);
        git(&world.repo(), &["commit", "-q", "-m", "docs"]);
        world.write("skip", "");
        world
    }
}

/// One line that says why, and nothing is held.
#[track_caller]
fn said_and_not_held(code: Option<i32>, said: &str, why: &str) {
    assert_eq!(code, Some(0), "{said}");
    let line = said.lines().find(|l| l.contains("weren't counted"));
    let line = line.unwrap_or_else(|| panic!("nothing about the count: {said}"));
    assert!(line.contains(why), "no `{why}` in: {line}");
}

#[test]
fn a_tool_that_skips_unchanged_work_holds_nothing() {
    let world = World::skipping_tool("out/r.xml");
    let (code, said) = world.run();
    said_and_not_held(code, &said, "was not written");
}

#[test]
fn a_report_path_that_preci_may_no_longer_read_holds_nothing() {
    let world = World::skipping_tool("out/r.xml");
    let other = world.tmp.path().join("elsewhere");
    fs::create_dir(&other).unwrap();
    fs::remove_dir_all(world.repo().join("out")).unwrap();
    link(&world.repo().join("out"), &other);
    let (code, said) = world.run();
    said_and_not_held(code, &said, "link");
}

#[test]
fn a_tool_that_runs_only_the_affected_tests_holds_nothing() {
    let world = World::new();
    world.write("said.txt", "===== 3 passed in 0.10s =====\n");
    world.write(".gitignore", "said.txt\n");
    world.write(
        ".preci.yml",
        "version: 1\nchecks:\n  unit:\n    run: [sh, -c, 'cat said.txt']\n    kind: test\n    parser: pytest\n",
    );
    git(&world.repo(), &["add", "-A"]);
    git(&world.repo(), &["commit", "-q", "-m", "base"]);
    let (code, said) = world.run();
    assert_eq!(code, Some(0), "{said}");
    git(&world.repo(), &["switch", "-q", "-c", "work"]);
    world.write("README.md", "more\n");
    git(&world.repo(), &["add", "-A"]);
    git(&world.repo(), &["commit", "-q", "-m", "docs"]);
    world.write("said.txt", "No tests found related to files changed\n");
    let (code, said) = world.run();
    said_and_not_held(code, &said, "no test count");
}

/// The branch committed the report, and the check did not write it again.
#[test]
fn a_committed_report_that_the_check_does_not_write_is_held() {
    let world = World::skipping_tool("out/r.xml");
    git(&world.repo(), &["add", "-f", "out/r.xml"]);
    git(&world.repo(), &["commit", "-q", "-m", "report"]);
    let (code, said) = world.run();
    assert_ne!(code, Some(0), "{said}");
    assert!(said.contains("weren't counted"), "{said}");
}

/// A rerun that left the report as it was says nothing about the test in it.
#[test]
fn a_rerun_that_writes_no_report_does_not_make_a_test_flaky() {
    let world = World::new();
    world.write("seed.xml", &junit("fresh_fail"));
    world.write(".gitignore", "out.xml\nran\n");
    let yml = format!(
        "version: 1\nchecks:\n  unit:\n    run: [sh, -c, '[ -f ran ] && exit 0; touch ran; cp seed.xml out.xml; exit 1']\n    rerun_failed: 1\n{}",
        report("out.xml")
    );
    world.write(".preci.yml", &yml);
    git(&world.repo(), &["add", "-A"]);
    git(&world.repo(), &["commit", "-q", "-m", "base"]);
    let (code, said) = world.run();
    assert_ne!(code, Some(0), "{said}");
    assert!(said.contains("fresh_fail"), "{said}");
    assert!(!said.contains("FLAKY"), "{said}");
}

/// The path is preci's own name for pytest's report, and one check names it.
#[test]
fn a_report_name_of_preci_s_that_a_check_names_is_not_taken_from_it() {
    let world = World::new();
    let path = ".preci/out/pytest-junit.xml";
    world.check(&format!("{}  other:\n    run: [pytest]\n", report(path)));
    world.write(path, "mine\n");
    let (_, said) = world.run();
    assert_eq!(world.read(path).as_deref(), Some("mine\n"), "{said}");
}
