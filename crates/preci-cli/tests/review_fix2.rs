//! Second look at `preci fix`: a push after two fixes, after `--keep` and after more edits, and what an
//! undo names. The world is the one of `review_fix.rs`.
#![cfg(debug_assertions)]

use std::fs;
use std::io::Write as _;
use std::path::Path;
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

/// Two fixes, and only what the second one changed is committed.
#[test]
fn a_push_is_held_for_the_fix_before_the_last_one_too() {
    let w = World::without_part("[x]");
    w.write("b.txt", BAD);
    w.config(&two_checks());
    w.ok(&["add", "fix"]);
    w.exits(1, &["run", "--agent"]);
    w.ok(&["fix", "fmt"]);
    w.ok(&["fix", "fmt2"]);
    w.git(&["add", "b.txt"]);
    w.git(&["commit", "-q", "-m", "only b"]);
    assert_eq!(w.git(&["show", "HEAD:a.txt"]), BAD, "control");
    let out = w.push();
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
}

/// What the first fix repaired is still missing in the commit after an undo of the second one, and
/// is no longer looked for once it was undone itself or committed.
#[test]
fn an_undo_takes_back_only_what_its_own_fix_repaired() {
    let w = World::without_part("[x]");
    w.write("b.txt", BAD);
    w.config(&two_checks());
    w.ok(&["add", "fix"]);
    w.ok(&["fix", "fmt"]);
    w.ok(&["fix", "fmt2"]);
    let held = |names: &[&str]| {
        // Only the held push counts, so the checks have to pass.
        for file in ["a.txt", "b.txt"] {
            assert_eq!(w.read(file).as_deref(), Some(GOOD), "control: {file}");
        }
        let out = w.push();
        let said = text(&out);
        assert_eq!(
            out.status.code(),
            Some(i32::from(!names.is_empty())),
            "{said}"
        );
        let line = said
            .lines()
            .find(|l| l.contains("what `preci fix` changed"));
        for file in ["a.txt", "b.txt"] {
            let named = line.is_some_and(|l| l.contains(file));
            assert_eq!(named, names.contains(&file), "{file}: {said}");
        }
    };
    held(&["a.txt", "b.txt"]);
    w.ok(&["fix", "--undo"]);
    assert_eq!(w.read("b.txt").as_deref(), Some(BAD), "control");
    // Repaired by hand, so not by a fix.
    w.write("b.txt", GOOD);
    held(&["a.txt"]);
    w.git(&["commit", "-q", "-m", "a", "a.txt"]);
    held(&[]);
}

/// The message has the command, and after it the push goes out, also with more work on top.
#[test]
fn a_push_goes_out_once_the_commit_has_the_fix() {
    let w = World::new(&write_good());
    w.ok(&["fix", "fmt"]);
    for file in ["a.txt", "good.txt"] {
        w.write(file, format!("{GOOD}four\n"));
    }
    let said = text(&w.push());
    assert!(said.contains("`git add a.txt && git commit`"), "{said}");
    w.git(&["add", "a.txt"]);
    w.git(&["commit", "-q", "-m", "fmt and four"]);
    let out = w.push();
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    // The fix is in a commit, so what comes now is only work that isn't committed.
    for file in ["a.txt", "good.txt"] {
        w.write(file, format!("{GOOD}four\nfive\n"));
    }
    let out = w.push();
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    assert!(text(&out).contains("2 changed files"), "{}", text(&out));
}

/// The commit had it, and preci did not see that commit go out.
#[test]
fn a_fix_in_an_earlier_commit_does_not_hold_a_push() {
    let w = World::new(&write_good());
    w.ok(&["fix", "fmt"]);
    w.git(&["commit", "-q", "-a", "-m", "fmt"]);
    for (extra, commit) in [("four\n", true), ("five\n", false)] {
        for file in ["a.txt", "good.txt"] {
            w.write(file, format!("{GOOD}{extra}"));
        }
        if commit {
            w.git(&["commit", "-q", "-a", "-m", "four"]);
        }
    }
    let out = w.push();
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
}

/// Line ends that git changes on the way into a commit are no difference.
#[test]
fn line_ends_that_git_converts_do_not_hold_a_push() {
    let w = World::without_part("[x]");
    w.write(".gitattributes", "* text=auto eol=crlf\n");
    w.write("good.txt", GOOD.replace('\n', "\r\n"));
    w.config(&yml(&write_good()));
    w.ok(&["add", "fix"]);
    w.ok(&["fix", "fmt"]);
    assert_eq!(w.push().status.code(), Some(1), "control");
    w.git(&["commit", "-q", "-a", "-m", "fmt"]);
    assert_eq!(w.git(&["show", "HEAD:a.txt"]), GOOD, "control");
    let out = w.push();
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
}

/// A file that the fix deleted is missing in the commit in its own way.
#[test]
fn a_push_is_held_for_a_file_that_the_fix_deleted() {
    let w = World::without_part("[x]");
    w.write("my old.txt", "x\n");
    w.config(&shell(&format!(
        "\"{}\" --write-file a.txt --from good.txt && git rm -q --cached \"my old.txt\" && git clean -q -f \"my old.txt\"",
        tool()
    )));
    w.ok(&["add", "fix"]);
    w.ok(&["fix", "fmt"]);
    assert_eq!(w.read("my old.txt"), None, "control");
    w.git(&["commit", "-q", "-m", "fmt", "a.txt"]);
    let out = w.push();
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    assert!(text(&out).contains("\"./my old.txt\""), "{}", text(&out));
    w.git(&["commit", "-q", "-a", "-m", "gone"]);
    assert_eq!(w.push().status.code(), Some(0));
}

/// The runs since the fix were about files that the undo has taken out again.
#[test]
fn after_an_undo_the_failure_from_before_the_fix_counts_again() {
    let w = World::without_part("[x]");
    w.write("b.txt", BAD);
    w.config(&two_checks());
    w.ok(&["add", "fix"]);
    w.exits(1, &["run", "--agent"]);
    w.ok(&["fix"]);
    w.ok(&["run", "--agent"]);
    let said = w.ok(&["fix"]);
    assert!(said.contains("nothing failed"), "control: {said}");
    w.ok(&["fix", "--undo"]);
    assert_eq!(w.read("a.txt").as_deref(), Some(BAD), "control");
    // The green run of `fmt` stays out when another check is repaired in between.
    w.ok(&["fix", "fmt2"]);
    assert_eq!(w.read("a.txt").as_deref(), Some(BAD), "control");
    w.ok(&["fix"]);
    assert_eq!(w.read("a.txt").as_deref(), Some(GOOD));

    // With the fix back, its own run counts, and after one more undo it doesn't.
    w.ok(&["fix", "--undo"]);
    w.ok(&["fix", "--undo"]);
    assert_eq!(w.read("a.txt").as_deref(), Some(GOOD), "control");
    let said = w.ok(&["fix"]);
    assert!(said.contains("nothing failed"), "{said}");
    w.ok(&["fix", "--undo"]);
    // Neither do the ones that the first undo made out of date.
    assert_eq!(w.read("a.txt").as_deref(), Some(BAD), "control");
    w.ok(&["fix"]);
    assert_eq!(w.read("a.txt").as_deref(), Some(GOOD));
    w.ok(&["fix", "--undo"]);
    // A run after the undo is about the files as they are.
    w.write("a.txt", GOOD);
    w.ok(&["run", "--agent"]);
    let said = w.ok(&["fix"]);
    assert!(said.contains("nothing failed"), "{said}");
}

/// They can be the only copy of somebody's work.
#[test]
fn removing_the_part_keeps_the_copies_of_an_undo_and_names_them() {
    let w = World::new(&write_good());
    w.ok(&["fix", "fmt"]);
    let said = w.ok(&["fix", "--undo"]);
    let folder_in = |said: &str| {
        let mut parts = said.split('`');
        let folder = parts.find(|part| part.contains("taken-"));
        folder.expect(said).to_string()
    };
    let folder = folder_in(&said);
    if cfg!(windows) {
        assert!(!folder.contains('/'), "{folder}");
    }
    assert_eq!(folder_in(&w.ok(&["remove", "fix", "--dry-run"])), folder);
    for _ in 0..2 {
        let said = w.ok(&["remove", "fix"]);
        assert_eq!(folder_in(&said), folder);
        let copy = fs::read_to_string(Path::new(&folder).join("a.txt"));
        assert_eq!(copy.unwrap(), GOOD);
    }
    let names = |dir: &Path| -> Vec<String> {
        let all = fs::read_dir(dir).unwrap();
        all.map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect()
    };
    let mine = Path::new(&folder).parent().unwrap();
    assert_eq!(names(mine), ["taken-1"]);
    assert_eq!(names(mine.parent().unwrap()).len(), 1);
}

#[test]
fn removing_the_git_hook_says_so_in_a_sentence() {
    let w = World::new(&write_good());
    w.ok(&["add", "git-hook"]);
    let said = w.ok(&["remove", "git-hook"]);
    assert!(said.contains("The git pre-push hook is removed."), "{said}");
}

/// `--keep` accepts a fix. It doesn't finish an undo.
#[test]
fn keep_does_not_accept_half_an_undo() {
    let w = World::new(&write_good());
    w.ok(&["fix", "fmt"]);
    w.crash("undo", &["fix", "--undo"]);
    let said = w.exits(1, &["fix", "--keep"]);
    assert!(said.contains("preci fix --undo"), "{said}");
    w.ok(&["fix", "--undo"]);
    assert_eq!(w.read("a.txt").as_deref(), Some(BAD));
}

/// The version from before the fix was staged and is committed. Then the work goes on.
#[test]
fn a_push_is_held_when_the_commit_has_the_old_version_and_the_file_was_edited_since() {
    let w = World::new(&write_good());
    w.write("a.txt", "one\n   two\nthree\n");
    w.git(&["add", "a.txt"]);
    w.ok(&["fix", "fmt"]);
    w.git(&["commit", "-q", "-m", "the old version"]);
    let out = w.push();
    assert_eq!(out.status.code(), Some(1), "control: {}", text(&out));
    for file in ["a.txt", "good.txt"] {
        w.write(file, format!("{GOOD}four\n"));
    }
    let out = w.push();
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
}

#[test]
fn a_push_is_held_for_a_fix_that_was_cut_short() {
    let w = World::new(&write_good());
    w.crash("fix", &["fix", "fmt"]);
    assert_eq!(w.read("a.txt").as_deref(), Some(GOOD), "control");
    let out = w.push();
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
}

#[test]
fn a_push_is_held_for_a_fix_that_was_cut_short_and_kept() {
    let w = World::new(&write_good());
    w.crash("fix", &["fix", "fmt"]);
    w.ok(&["fix", "--keep"]);
    let out = w.push();
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
}

/// A check about `a.txt`, whose fix also does `more`.
fn with_paths(more: &str) -> World {
    let w = World::without_part("[x]");
    w.write("theirs.txt", "old\n");
    w.config(
        &shell(&format!(
            "{more} && \"{}\" --write-file a.txt --from good.txt",
            tool()
        ))
        .replace("    shell: true\n", "    shell: true\n    paths: [a.txt]\n"),
    );
    w.ok(&["add", "fix"]);
    w
}

/// Who agrees to `--force` has to know about each file that it takes.
#[test]
fn an_undo_names_everything_that_force_would_replace() {
    let w = with_paths(&format!(
        "\"{}\" --write-file theirs.txt --from good.txt",
        tool()
    ));
    w.ok(&["fix", "fmt"]);
    let said = w.exits(1, &["fix", "--undo"]);
    assert!(said.contains("theirs.txt"), "control: {said}");
    w.write("a.txt", "edited\n");
    let said = w.exits(1, &["fix", "--undo"]);
    assert!(said.contains("a.txt"), "control: {said}");
    assert!(said.contains("theirs.txt"), "{said}");
}

/// Somebody else staged a file during the fix, which is about another one.
#[test]
fn an_undo_does_not_unstage_the_work_of_others_without_a_word() {
    let w = with_paths("git add theirs.txt");
    w.write("theirs.txt", "new work\n");
    w.ok(&["fix", "fmt"]);
    let staged = || w.git(&["diff", "--cached", "--name-only"]);
    assert_eq!(staged(), "theirs.txt\n", "control");
    let said = text(&w.command(&["fix", "--undo"]).output().unwrap());
    assert!(
        staged() == "theirs.txt\n" || said.contains("theirs.txt"),
        "{said}"
    );
}
