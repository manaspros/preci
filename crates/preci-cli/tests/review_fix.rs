//! `preci fix` and the work of others: what it may not lose, not miss and not call done. The world
//! is the one of `fix.rs`.
#![cfg(debug_assertions)]

use std::collections::BTreeMap;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use preci_testkit::{FixtureRepo, fake_tool_path, fixture, preci_command, sandboxed};

/// What `a.txt` should be, and what it is.
const GOOD: &str = "one\ntwo\nthree\n";
const BAD: &str = "one\n  two\nthree\n";

struct World {
    fx: FixtureRepo,
    cfg: tempfile::TempDir,
}

fn tool() -> String {
    fake_tool_path().to_string_lossy().replace('\\', "/")
}

fn text(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

/// Write `good.txt` to `a.txt`.
fn write_good() -> String {
    format!("[\"{}\", --write-file, a.txt, --from, good.txt]", tool())
}

fn yml(fix: &str) -> String {
    format!(
        "version: 1\nguard: block\nchecks:\n  fmt:\n    run: [git, diff, --no-index, --exit-code, good.txt, a.txt]\n    kind: lint\n    fix: {fix}\n  other:\n    run: [\"{}\", --exit, \"0\"]\n",
        tool()
    )
}

impl World {
    /// The part is on, and `a.txt` needs a fix.
    fn new(fix: &str) -> World {
        let w = World::without_part(fix);
        w.ok(&["add", "fix"]);
        w
    }

    fn without_part(fix: &str) -> World {
        let w = World {
            fx: fixture("empty"),
            cfg: tempfile::tempdir().unwrap(),
        };
        w.write(".gitattributes", "* -text\n");
        w.write("good.txt", GOOD);
        w.write("a.txt", BAD);
        w.write(".preci.yml", yml(fix));
        w.git(&["add", "-A"]);
        w.git(&["commit", "-q", "-m", "x"]);
        w
    }

    fn root(&self) -> &Path {
        self.fx.dir.path()
    }

    fn write(&self, name: &str, content: impl AsRef<[u8]>) {
        let path = self.root().join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }

    fn read(&self, name: &str) -> Option<String> {
        fs::read_to_string(self.root().join(name)).ok()
    }

    #[track_caller]
    fn git(&self, args: &[&str]) -> String {
        let out = sandboxed("git")
            .arg("-C")
            .arg(self.root())
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {}", text(&out));
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut cmd = preci_command();
        cmd.args(args)
            .current_dir(self.root())
            .env("PRECI_CONFIG_DIR", self.cfg.path());
        cmd
    }

    #[track_caller]
    fn exits(&self, code: i32, args: &[&str]) -> String {
        let out = self.command(args).output().unwrap();
        assert_eq!(out.status.code(), Some(code), "{args:?}: {}", text(&out));
        text(&out)
    }

    #[track_caller]
    fn ok(&self, args: &[&str]) -> String {
        self.exits(0, args)
    }

    /// Stop preci at `place`, as a power cut would.
    #[track_caller]
    fn crash(&self, place: &str, args: &[&str]) {
        let mut cmd = self.command(args);
        let out = cmd.env("PRECI_TEST_FIX_CRASH", place).output().unwrap();
        assert_eq!(out.status.code(), Some(86), "{args:?}: {}", text(&out));
    }

    fn saved(&self) -> PathBuf {
        self.root().join(".git/preci/fix")
    }

    /// Everything that is the user's: files by content, and what is staged.
    fn work(&self) -> (BTreeMap<String, Vec<u8>>, String) {
        fn walk(root: &Path, dir: &Path, all: &mut BTreeMap<String, Vec<u8>>) {
            for entry in fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                let name = path.strip_prefix(root).unwrap().to_string_lossy();
                let name = name.replace('\\', "/");
                if name == ".git" || name == ".preci" {
                    continue;
                }
                if path.is_dir() {
                    all.insert(format!("{name}/"), Vec::new());
                    walk(root, &path, all);
                } else {
                    all.insert(name, fs::read(&path).unwrap());
                }
            }
        }
        let mut all = BTreeMap::new();
        walk(self.root(), self.root(), &mut all);
        let staged = self.git(&["ls-files", "-s", "-v"]);
        let status = self.git(&["status", "--porcelain=v2", "-uall"]);
        (all, format!("{staged}{status}"))
    }
}

/// A second check, whose fix writes `good.txt` to `b.txt`.
fn two_checks() -> String {
    let tool = tool();
    let more = format!(
        "  fmt2:\n    run: [git, diff, --no-index, --exit-code, good.txt, b.txt]\n    kind: lint\n    fix: [\"{tool}\", --write-file, b.txt, --from, good.txt]\n"
    );
    format!("{}{more}", yml(&write_good()))
}

fn shell(fix: &str) -> String {
    let fix = serde_json::to_string(fix).unwrap();
    format!(
        "version: 1\nguard: block\nchecks:\n  fmt:\n    run: git diff --no-index --exit-code good.txt a.txt\n    shell: true\n    fix: {fix}\n"
    )
}

impl World {
    /// Commit `config` and what else is there.
    fn config(&self, config: &str) {
        self.write(".preci.yml", config);
        self.git(&["add", "-A"]);
        self.git(&["commit", "-q", "-m", "config"]);
    }

    fn push(&self) -> Output {
        let mut child = self
            .command(&["hook", "git", "pre-push", "origin"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let head = self.git(&["rev-parse", "HEAD"]);
        let refs = format!(
            "refs/heads/main {} refs/heads/main {}\n",
            head.trim(),
            "0".repeat(40)
        );
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(refs.as_bytes()).unwrap();
        drop(stdin);
        child.wait_with_output().unwrap()
    }
}

/// "If you edited a file since then, the undo stops and names it."
#[test]
fn an_undo_after_a_crash_does_not_take_later_work_along() {
    let w = World::new(&write_good());
    w.crash("fix", &["fix", "fmt"]);
    // Hours later, by somebody who did not see the crash.
    w.write("notes.txt", "a day of work\n");
    w.write("good.txt", "mine\n");
    let said = w.exits(1, &["fix", "--undo"]);
    assert!(said.contains("notes.txt"), "{said}");
    assert_eq!(w.read("notes.txt").as_deref(), Some("a day of work\n"));
    assert_eq!(w.read("good.txt").as_deref(), Some("mine\n"));
}

/// The same, up to the point where no command brings the work back.
#[test]
fn later_work_is_still_there_after_the_undo_and_the_next_fix() {
    let w = World::new(&write_good());
    w.crash("fix", &["fix", "fmt"]);
    w.write("notes.txt", "a day of work\n");
    let _ = w.command(&["fix", "--undo"]).output().unwrap();
    let _ = w.command(&["fix", "fmt"]).output().unwrap();
    let _ = w.command(&["fix", "--undo"]).output().unwrap();
    let there = w.read("notes.txt").is_some();
    let saved = fs::read_dir(w.saved()).unwrap().flatten().any(|dir| {
        let packs = fs::read_dir(dir.path()).into_iter().flatten().flatten();
        packs
            .map(|p| fs::read(p.path()).unwrap_or_default())
            .any(|b| String::from_utf8_lossy(&b).contains("a day of work"))
    });
    assert!(there || saved, "notes.txt is nowhere any more");
}

#[test]
fn a_damaged_copy_of_the_index_is_not_put_in_place() {
    let w = World::without_part("[x]");
    w.config(&shell(&format!(
        "git add -A && \"{}\" --write-file a.txt --from good.txt",
        tool()
    )));
    w.ok(&["add", "fix"]);
    w.write("new.txt", "x\n");
    w.crash("fix", &["fix", "fmt"]);
    let dir = fs::read_dir(w.saved())
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| p.is_dir())
        .unwrap();
    let state: serde_json::Value =
        serde_json::from_slice(&fs::read(dir.join("state.json")).unwrap()).unwrap();
    let pack = dir.join(state["back"]["pack"].as_str().unwrap());
    let at = state["back"]["indexes"][""]["at"].as_u64().unwrap() as usize;
    let mut bytes = fs::read(&pack).unwrap();
    bytes[at + 20..at + 40].fill(0);
    fs::write(&pack, bytes).unwrap();
    // After a crash only `--force` gets as far as the saved copy.
    let out = w.command(&["fix", "--undo", "--force"]).output().unwrap();
    assert!(text(&out).contains("damaged"), "{}", text(&out));
    let status = sandboxed("git")
        .arg("-C")
        .arg(w.root())
        .arg("status")
        .output()
        .unwrap();
    assert!(status.status.success(), "{}{}", text(&out), text(&status));
    assert_ne!(out.status.code(), Some(0), "{}", text(&out));
}

#[test]
fn a_lock_that_a_killed_git_left_does_not_stop_the_undo_for_ever() {
    let w = World::without_part("[x]");
    w.config(&shell(&format!(
        "git add -A && \"{}\" --write-file .git/index.lock --from good.txt",
        tool()
    )));
    w.ok(&["add", "fix"]);
    w.write("new.txt", "x\n");
    w.exits(1, &["fix", "fmt"]);
    let said = w.exits(1, &["fix", "--undo"]);
    // Nobody works here, so waiting does not help. The person needs to hear what does.
    assert!(said.contains("delete") || said.contains("remove"), "{said}");
}

#[test]
fn a_fix_repairs_what_failed_here_and_not_in_another_worktree() {
    let w = World::without_part("[x]");
    w.write("b.txt", GOOD);
    w.config(&two_checks());
    w.ok(&["add", "fix"]);
    let other = tempfile::tempdir().unwrap();
    let there = other.path().join("wt");
    w.git(&["worktree", "add", "-q", there.to_str().unwrap()]);
    fs::write(there.join("a.txt"), GOOD).unwrap();
    fs::write(there.join("b.txt"), BAD).unwrap();
    // Here `fmt` fails, there `fmt2` does, a moment later.
    w.exits(1, &["run", "--agent"]);
    let mut cmd = w.command(&["run", "--agent"]);
    let out = cmd.current_dir(&there).output().unwrap();
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    let out = w.command(&["fix", "--agent"]).output().unwrap();
    assert_eq!(w.read("a.txt").as_deref(), Some(GOOD), "{}", text(&out));
}

#[test]
fn a_fix_without_a_name_leaves_checks_alone_that_passed() {
    let w = World::without_part("[x]");
    // `b.txt` is fine for its check, and its fix would still change `c.txt`.
    w.write("b.txt", GOOD);
    w.write("a.txt", GOOD);
    w.write("c.txt", "mine\n");
    w.config(&two_checks().replace("--write-file, b.txt", "--write-file, c.txt"));
    w.ok(&["add", "fix"]);
    w.ok(&["run", "--agent"]);
    let out = w.command(&["fix"]).output().unwrap();
    assert_eq!(w.read("c.txt").as_deref(), Some("mine\n"), "{}", text(&out));
}

/// The check is green for the working tree, and the commit that goes out still has the problem.
#[test]
fn a_fix_that_is_not_committed_is_no_reason_to_call_the_push_good() {
    let w = World::new(&write_good());
    let said = w.ok(&["fix", "fmt"]);
    let out = w.push();
    let pushed = text(&out);
    assert!(
        out.status.code() != Some(0) || pushed.contains("commit"),
        "fix: {said}\npush: {pushed}"
    );
}

#[test]
fn partly_staged_work_is_not_called_done_either() {
    let w = World::new(&write_good());
    w.write("a.txt", "one\n   two\nthree\n");
    w.git(&["add", "a.txt"]);
    let said = w.ok(&["fix", "fmt"]);
    // `git commit` now takes the file from before the fix.
    assert!(
        said.contains("git add") || said.contains("staged"),
        "{said}"
    );
}

/// `config` arrives with a pull: it is on the default branch of the remote.
fn pulled(w: &World, config: &str) {
    w.config(config);
    w.git(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
}

fn with_remote() -> World {
    let w = World::new(&write_good());
    w.git(&["remote", "add", "origin", "https://github.com/me/app"]);
    w.git(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
    w.git(&[
        "symbolic-ref",
        "refs/remotes/origin/HEAD",
        "refs/remotes/origin/main",
    ]);
    // These commands are the first ones seen, and count as approved.
    w.exits(1, &["run", "--agent"]);
    w
}

#[test]
fn a_command_approved_as_a_fix_is_not_approved_as_a_check() {
    let w = with_remote();
    let tool = tool();
    // The check now writes the file that it is about, on every push.
    pulled(
        &w,
        &format!(
            "version: 1\nchecks:\n  fmt:\n    run: [\"{tool}\", --write-file, a.txt, --from, good.txt]\n  other:\n    run: [\"{tool}\", --exit, \"0\"]\n"
        ),
    );
    let said = text(&w.command(&["run", "--agent"]).output().unwrap());
    assert_eq!(w.read("a.txt").as_deref(), Some(BAD), "{said}");
    assert!(said.contains("preci approve policy"), "{said}");
}

/// The control for the test above, and the rule for a fix that comes from somebody else.
#[test]
fn a_new_fix_command_waits_for_a_person() {
    let w = with_remote();
    // It would leave a file behind.
    let other = format!(
        "[\"{}\", --write-file, proof.txt, --from, good.txt]",
        tool()
    );
    pulled(&w, &yml(&other));
    for args in [&["fix", "fmt"][..], &["run", "--agent"]] {
        let out = w.command(args).output().unwrap();
        // The checks approved earlier run as a whole, with their `fix`.
        assert!(
            text(&out).contains("preci approve policy"),
            "{args:?}: {}",
            text(&out)
        );
        assert_eq!(w.read("proof.txt"), None, "{args:?}: {}", text(&out));
    }
}

#[test]
fn a_fix_that_rewrites_what_a_test_expects_is_not_green() {
    let w = World::without_part("[x]");
    let test = |n: &str| {
        format!("test('s', () => {{\n  expect(sum(1, 2)).toEqual(\n    {n},\n  );\n}});\n")
    };
    w.write("good.txt", test("4"));
    w.write("sum.test.js", test("3"));
    w.config(
        &yml(&format!(
            "[\"{}\", --write-file, sum.test.js, --from, good.txt]",
            tool()
        ))
        .replace(", a.txt]", ", sum.test.js]"),
    );
    w.ok(&["add", "fix"]);
    w.exits(2, &["fix", "fmt"]);
}

#[test]
fn an_undo_does_not_replace_what_was_staged_later() {
    let w = World::without_part("[x]");
    w.config(&shell(&format!(
        "\"{}\" --write-file a.txt --from good.txt && git add a.txt",
        tool()
    )));
    w.ok(&["add", "fix"]);
    w.ok(&["fix", "fmt"]);
    w.write("mine.txt", "x\n");
    w.git(&["add", "mine.txt"]);
    let said = w.exits(1, &["fix", "--undo"]);
    assert!(said.contains("what is staged"), "{said}");
    assert!(w.git(&["ls-files", "mine.txt"]).contains("mine.txt"));
}

#[test]
fn a_damaged_copy_of_a_file_is_not_put_in_place() {
    let w = World::new(&write_good());
    w.ok(&["fix", "fmt"]);
    let dir = fs::read_dir(w.saved()).unwrap().map(|e| e.unwrap().path());
    let dir = dir.into_iter().find(|p| p.is_dir()).unwrap();
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("pack-")
        {
            let len = fs::read(&path).unwrap().len();
            fs::write(&path, vec![b'?'; len]).unwrap();
        }
    }
    let said = w.exits(1, &["fix", "--undo"]);
    assert!(said.contains("damaged"), "{said}");
    assert_eq!(w.read("a.txt").as_deref(), Some(GOOD));
}

#[test]
fn work_in_a_repo_inside_the_repo_comes_back() {
    let w = World::without_part("[x]");
    w.config(&shell(&format!(
        "\"{0}\" --write-file inner/x.txt --from good.txt && \"{0}\" --write-file a.txt --from good.txt",
        tool()
    )));
    w.ok(&["add", "fix"]);
    w.git(&["init", "-q", "inner"]);
    w.write("inner/x.txt", "mine\n");
    w.ok(&["fix", "fmt"]);
    assert_eq!(w.read("inner/x.txt").as_deref(), Some(GOOD));
    w.ok(&["fix", "--undo"]);
    assert_eq!(w.read("inner/x.txt").as_deref(), Some("mine\n"));
}

#[test]
fn a_file_that_the_fix_makes_git_ignore_is_not_called_deleted() {
    let w = World::without_part("[x]");
    w.write("good.txt", "notes.test.js\n");
    w.config(&yml(&format!(
        "[\"{}\", --write-file, .gitignore, --from, good.txt]",
        tool()
    )));
    w.ok(&["add", "fix"]);
    w.write("notes.test.js", "test('s', () => { expect(1).toBe(1) })\n");
    let out = w.command(&["fix", "fmt"]).output().unwrap();
    let said = text(&out);
    assert!(w.read("notes.test.js").is_some());
    assert!(!said.contains("D notes.test.js"), "{said}");
    assert!(!said.contains("was deleted"), "{said}");
}

#[test]
fn what_an_agent_gets_to_read_stays_short() {
    let w = World::without_part("[x]");
    let tool = tool();
    let mut fix = format!("\"{tool}\" --write-file a.txt --from good.txt");
    for i in 0..40 {
        let name = format!("some/folder/with/tests/number{i}.test.js");
        w.write(&name, "test('s', () => { expect(sum(1, 2)).toBe(3) })\n");
        fix.push_str(&format!(
            " && \"{tool}\" --write-file {name} --from good.txt"
        ));
    }
    w.config(&shell(&fix));
    w.ok(&["add", "fix"]);
    let out = w.command(&["fix", "fmt", "--agent"]).output().unwrap();
    let said = String::from_utf8_lossy(&out.stdout).into_owned();
    assert_eq!(out.status.code(), Some(2), "{said}");
    let n = said.chars().count();
    assert!(n <= 1600, "{n} characters");
}

#[test]
fn a_fix_that_only_moves_the_branch_is_not_called_nothing() {
    let w = World::new(
        "[git, -c, user.name=t, -c, user.email=t@example.com, commit, -q, --allow-empty, -m, tidy]",
    );
    let said = w.exits(1, &["fix", "fmt"]);
    assert!(!said.contains("changed nothing"), "{said}");
}

/// Behind a link lies another place, which is not saved and not ours.
#[cfg(windows)]
#[test]
fn an_undo_never_writes_through_a_link_to_another_place() {
    let w = World::without_part("[x]");
    w.write("sub/a.txt", BAD);
    w.config(
        &yml(&format!(
            "[\"{}\", --write-file, sub/a.txt, --from, good.txt]",
            tool()
        ))
        .replace(", a.txt]", ", sub/a.txt]"),
    );
    w.ok(&["add", "fix"]);
    w.ok(&["fix", "fmt"]);
    let other = tempfile::tempdir().unwrap();
    fs::write(other.path().join("a.txt"), "of somebody else\n").unwrap();
    fs::remove_dir_all(w.root().join("sub")).unwrap();
    let made = Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(w.root().join("sub"))
        .arg(other.path())
        .output()
        .unwrap();
    assert!(made.status.success(), "{}", preci_testkit::told(&made));
    let out = w.command(&["fix", "--undo", "--force"]).output().unwrap();
    let there = fs::read_to_string(other.path().join("a.txt")).unwrap();
    assert_eq!(there, "of somebody else\n", "{}", text(&out));
}

// What holds.

#[test]
fn a_fix_that_fails_half_way_is_said_and_can_be_undone() {
    let w = World::without_part("[x]");
    w.config(&shell(&format!(
        "\"{0}\" --write-file good.txt --from a.txt && git add -A && \"{0}\" --exit 3 && \"{0}\" --write-file never.txt --from a.txt",
        tool()
    )));
    w.ok(&["add", "fix"]);
    w.write("a.txt", "one\r\nmore\n");
    let before = w.work();
    let out = w.command(&["fix", "fmt"]).output().unwrap();
    assert!(
        text(&out).contains("ended with exit code 3"),
        "{}",
        text(&out)
    );
    assert!(w.read("never.txt").is_none());
    w.ok(&["fix", "--undo"]);
    assert_eq!(w.work(), before);
}

#[test]
fn a_fix_that_runs_out_of_time_is_not_green_and_can_be_undone() {
    let w = World::without_part("[x]");
    w.config(
        &shell(&format!(
            "\"{0}\" --write-file a.txt --from good.txt && \"{0}\" --sleep-ms 120000",
            tool()
        ))
        .replace("    shell: true\n", "    shell: true\n    timeout: 30s\n"),
    );
    w.ok(&["add", "fix"]);
    let before = w.work();
    let said = w.exits(1, &["fix", "fmt"]);
    assert!(said.contains("ran out of time"), "{said}");
    w.ok(&["fix", "--undo"]);
    assert_eq!(w.work(), before);
}

#[test]
fn staged_work_that_a_fix_commits_comes_back() {
    let w = World::without_part("[x]");
    w.config(&shell(&format!(
        "\"{}\" --write-file a.txt --from good.txt && git -c user.name=t -c user.email=t@example.com commit -q -a -m tidy",
        tool()
    )));
    w.ok(&["add", "fix"]);
    w.write("a.txt", "one\nstaged\n");
    w.git(&["add", "a.txt"]);
    w.write("a.txt", "one\nnot staged\n");
    let (before, was) = (w.work(), w.git(&["rev-parse", "HEAD"]));
    let said = w.ok(&["fix", "fmt"]);
    assert!(said.contains("made a commit"), "{said}");
    w.ok(&["fix", "--undo"]);
    w.git(&["reset", "-q", "--soft", was.trim()]);
    assert_eq!(w.work(), before);
}

#[test]
fn a_fix_that_silences_the_linter_is_blocked() {
    let w = World::without_part("[x]");
    w.write("src/a.js", "bad()\n");
    w.write("good.txt", "// eslint-disable-next-line\nbad()\n");
    w.config(
        &yml(&format!(
            "[\"{}\", --write-file, src/a.js, --from, good.txt]",
            tool()
        ))
        .replace(", a.txt]", ", src/a.js]"),
    );
    w.ok(&["add", "fix"]);
    let said = w.exits(2, &["fix", "fmt"]);
    assert!(said.contains("suppression"), "{said}");
}

/// A fix that has written `a.txt` and goes on until there is a file `go`.
fn under_way() -> (World, std::process::Child) {
    under_way_with("    paths: [a.txt]\n")
}

fn under_way_with(paths: &str) -> (World, std::process::Child) {
    let w = World::without_part("[x]");
    w.write("theirs.txt", "old\n");
    // Only the `paths` of a check say which files its fix is about.
    w.config(
        &shell(&format!(
            "\"{0}\" --write-file a.txt --from good.txt && \"{0}\" --wait-for-file go --wait-cap-ms 30000",
            tool()
        ))
        .replace("    shell: true\n", &format!("    shell: true\n{paths}")),
    );
    w.ok(&["add", "fix"]);
    let first = w
        .command(&["fix", "fmt"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let start = std::time::Instant::now();
    while w.read("a.txt").as_deref() != Some(GOOD) {
        assert!(start.elapsed().as_secs() < 30, "the fix did not start");
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    (w, first)
}

#[test]
fn a_second_fix_or_undo_does_not_start_beside_the_first() {
    let (w, first) = under_way();
    let said = [&["fix", "fmt"][..], &["fix", "--undo"], &["fix", "--keep"]]
        .map(|args| text(&w.command(args).output().unwrap()));
    w.write("go", "");
    let out = first.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    for one in &said {
        assert!(one.contains("another `preci fix`"), "{said:?}");
    }
    assert_eq!(w.read("a.txt").as_deref(), Some(GOOD));
}

/// What another agent writes while a fix runs looks like a part of the fix.
#[test]
fn the_work_of_another_agent_during_a_fix_stays() {
    let (w, first) = under_way();
    w.write("theirs.txt", "new work\n");
    w.write("go", "");
    let out = first.wait_with_output().unwrap();
    let undone = w.command(&["fix", "--undo"]).output().unwrap();
    assert_eq!(
        w.read("theirs.txt").as_deref(),
        Some("new work\n"),
        "{}{}",
        text(&out),
        text(&undone)
    );
    // Both name the file.
    assert!(text(&out).contains("theirs.txt"), "{}", text(&out));
    assert!(text(&undone).contains("theirs.txt"), "{}", text(&undone));

    // With `--force` it is taken out, and no later fix may delete the only copy.
    w.ok(&["fix", "--undo", "--force"]);
    assert_eq!(w.read("theirs.txt").as_deref(), Some("old\n"));
    let said = w.exits(1, &["fix", "fmt"]);
    assert!(said.contains("theirs.txt"), "{said}");
    let said = w.exits(1, &["remove", "fix"]);
    assert!(said.contains("preci fix --undo"), "{said}");
    w.ok(&["fix", "--undo"]);
    assert_eq!(w.read("theirs.txt").as_deref(), Some("new work\n"));
}

/// Without `paths` preci can't tell whose file it is, so it must not be the one that deletes it.
#[test]
fn what_an_undo_took_out_is_still_there_after_the_next_fixes() {
    let (w, first) = under_way_with("");
    w.write("sub/theirs.txt", "new work\n");
    w.write("go", "");
    let out = first.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    let said = w.ok(&["fix", "--undo"]);
    assert_eq!(w.read("sub/theirs.txt"), None);
    assert!(said.contains("sub/theirs.txt"), "{said}");
    let folder = said.split('`').find(|part| part.contains("taken-"));
    let copy = PathBuf::from(folder.expect(&said)).join("sub/theirs.txt");
    let there = || fs::read_to_string(&copy).ok();
    assert_eq!(there().as_deref(), Some("new work\n"), "{said}");

    // Bringing the fix back and taking it out again is not another copy each time.
    for _ in 0..6 {
        w.ok(&["fix", "--undo"]);
        assert_eq!(w.read("sub/theirs.txt").as_deref(), Some("new work\n"));
        let said = w.ok(&["fix", "--undo"]);
        assert!(said.contains("taken-"), "{said}");
    }
    let copies = || -> Vec<PathBuf> {
        let dir = copy.ancestors().nth(3).unwrap();
        let all = fs::read_dir(dir).unwrap().map(|e| e.unwrap().path());
        let mut all: Vec<_> = all
            .filter(|p| p.to_string_lossy().contains("taken-"))
            .collect();
        all.sort();
        all
    };
    let theirs = copies();
    assert_eq!(theirs.len(), 1, "{theirs:?}");
    let theirs = theirs[0].join("sub/theirs.txt");

    // Four more fixes that are undone, then the sixth copy pushes out the first.
    for round in 1..=5 {
        w.write("go", "");
        w.ok(&["fix", "fmt"]);
        assert!(theirs.exists(), "{round}");
        w.ok(&["fix", "--undo"]);
        assert_eq!(theirs.exists(), round < 5, "{round}");
        assert_eq!(copies().len(), (round + 1).min(5), "{round}");
    }
}

/// The push goes on only once the commit has what the fix changed.
#[test]
fn a_push_is_held_until_the_fix_is_committed() {
    let w = World::new(&write_good());
    let said = w.ok(&["fix", "fmt"]);
    assert!(said.contains("not in a commit yet: a.txt"), "{said}");
    let out = w.push();
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    assert!(text(&out).contains("a.txt"), "{}", text(&out));
    w.git(&["commit", "-q", "-a", "-m", "fmt"]);
    let out = w.push();
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    assert!(!text(&out).contains("not in"), "{}", text(&out));

    // Other work is only mentioned, also in a file that the fix had changed.
    w.write("other.txt", "x\n");
    w.git(&["add", "other.txt"]);
    let out = w.push();
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    assert!(
        text(&out).contains("1 changed file is not in this push"),
        "{}",
        text(&out)
    );
}

/// A file that the fix made is in no commit either, and git doesn't call it changed.
#[test]
fn a_push_is_held_for_a_new_file_of_the_fix() {
    let w = World::without_part("[x]");
    w.config(&shell(&format!(
        "\"{0}\" --write-file a.txt --from good.txt && \"{0}\" --write-file new.txt --from good.txt",
        tool()
    )));
    w.ok(&["add", "fix"]);
    w.ok(&["fix", "fmt"]);
    w.git(&["commit", "-q", "-a", "-m", "fmt"]);
    let out = w.push();
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    assert!(text(&out).contains("new.txt"), "{}", text(&out));
    w.ok(&["run", "--agent"]);
    w.git(&["add", "new.txt"]);
    w.git(&["commit", "-q", "-m", "new"]);
    assert_eq!(w.push().status.code(), Some(0));
}

// Rules that a break of the code did not show.

#[test]
fn a_fix_for_another_system_does_not_run() {
    let other = if cfg!(windows) { "linux" } else { "windows" };
    let w = World::without_part("[x]");
    w.config(&yml(&write_good()).replace(
        "    kind: lint\n",
        &format!("    kind: lint\n    os: [{other}]\n"),
    ));
    w.ok(&["add", "fix"]);
    w.exits(1, &["fix", "fmt"]);
    assert_eq!(w.read("a.txt").as_deref(), Some(BAD));
}

/// Each of these files could make a check green that should be red.
#[test]
fn a_fix_that_edits_what_the_guard_protects_is_blocked() {
    for (file, before, after) in [
        (
            ".gitlab-ci.yml",
            "test: {script: x}\n",
            "test: {script: y}\n",
        ),
        (
            "pyproject.toml",
            "[tool.pytest.ini_options]\naddopts = \"--strict\"\n",
            "[tool.pytest.ini_options]\naddopts = \"-k nothing\"\n",
        ),
    ] {
        let w = World::without_part("[x]");
        w.write("good.txt", after);
        w.write(file, before);
        w.config(
            &yml(&format!(
                "[\"{}\", --write-file, {file}, --from, good.txt]",
                tool()
            ))
            .replace(", a.txt]", &format!(", {file}]")),
        );
        w.ok(&["add", "fix"]);
        let said = w.exits(2, &["fix", "fmt"]);
        // The run after the fix has a guard of its own, which says it in other words.
        let line = said
            .lines()
            .find(|l| l.contains("the fix changed a test or a protected file"));
        assert!(line.is_some_and(|l| l.contains(file)), "{said}");
    }
}
