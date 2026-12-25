//! `preci fix`: repairs on demand, shows what changed, checks again, and can be taken back to the
//! byte. The check is `git diff --no-index`, so it fails until a file is as it should be.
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
        fs::write(w.cfg.path().join("computer"), "16000 12000 8").unwrap();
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
            .env("PRECI_CONFIG_DIR", self.cfg.path())
            // So that nothing here waits for the memory of the real computer.
            .env("PRECI_TEST_MACHINE", self.cfg.path().join("computer"));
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

#[test]
fn never_added_there_is_no_trace_of_it() {
    let w = World::without_part(&write_good());
    let said = w.exits(1, &["run", "--agent"]);
    assert!(!said.contains("preci fix"), "{said}");
    let said = w.exits(1, &["fix"]);
    assert!(said.contains("`preci add fix`"), "{said}");
    assert!(!w.saved().exists());
    assert_eq!(w.read("a.txt").unwrap(), BAD);
}

/// Whoever reads both streams in the order in which they come sees the answer last.
#[test]
fn nothing_is_said_after_the_answer() {
    let w = World::new(&write_good());
    let file = w.cfg.path().join("both");
    for args in [&["run", "--agent", "--fresh"][..], &["run", "--fresh"]] {
        let both = fs::File::create(&file).unwrap();
        let status = w
            .command(args)
            // Ten times in a second instead of once in half a minute.
            .env("PRECI_TEST_QUIET_MS", "100")
            .stdout(both.try_clone().unwrap())
            .stderr(both)
            .status()
            .unwrap();
        assert_eq!(status.code(), Some(1));
        let said = fs::read_to_string(&file).unwrap();
        let note = said.rfind("is still going after").expect(&said);
        let answer = said.find("1 of 2 checks failed").expect(&said);
        assert!(note < answer, "{said}");
    }
}

#[test]
fn the_digest_names_the_fix_and_the_fix_repairs() {
    let w = World::new(&write_good());
    // The answer is on stdout. That the run is still going is said on stderr.
    let out = w.command(&["run", "--agent"]).output().unwrap();
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    let said = String::from_utf8_lossy(&out.stdout).into_owned();
    let last = said.trim_end().lines().last().unwrap();
    assert!(last.starts_with("next: preci fix fmt"), "{said}");
    assert!(last.contains("preci log "), "{said}");

    let before = w.work();
    let said = w.ok(&["fix", "--agent"]);
    assert!(said.contains("1 file changed (+1 −1)"), "{said}");
    assert!(said.contains("M a.txt  +1 −1"), "{said}");
    assert!(said.contains("`preci fix --undo`"), "{said}");
    assert!(said.contains("preci ✓ 1 check passed"), "{said}");
    assert_eq!(w.read("a.txt").unwrap(), GOOD);

    let said = w.ok(&["fix", "--undo"]);
    assert!(said.contains("a.txt"), "{said}");
    assert_eq!(w.work(), before);
    // Again: the fix is back.
    w.ok(&["fix", "--undo"]);
    assert_eq!(w.read("a.txt").unwrap(), GOOD);
}

#[test]
fn a_fix_that_changes_nothing_keeps_the_way_back_from_the_one_before() {
    let w = World::new(&write_good());
    w.ok(&["fix", "fmt"]);
    let said = w.ok(&["fix", "fmt"]);
    assert!(said.contains("changed nothing"), "{said}");
    w.ok(&["fix", "--undo"]);
    assert_eq!(w.read("a.txt").unwrap(), BAD);
}

/// A repo with everything that is hard to put back, and a fix that touches all of it.
fn hard() -> World {
    let tool = tool();
    let fix = format!(
        "git mv keep/moved.txt keep/there.txt && git add -A && git rm -q -f --cached partly.txt && \"{tool}\" --write-file partly.txt --from good.txt && \"{tool}\" --write-file new.txt --from good.txt && \"{tool}\" --write-file crlf.txt --from good.txt && \"{tool}\" --write-file a.txt --from good.txt && git rm -q -r -f gone && \"{tool}\" --write-file made.txt --from good.txt"
    );
    let quoted = serde_json::to_string(&fix).unwrap();
    let w = World::without_part("[x]");
    let config = format!(
        "version: 1\nchecks:\n  fmt:\n    run: git diff --no-index --exit-code good.txt a.txt\n    shell: true\n    fix: {quoted}\n"
    );
    w.write(".preci.yml", config);
    w.write("partly.txt", "1\n2\n3\n4\n5\n");
    w.write("keep/moved.txt", "moved\n");
    w.write("crlf.txt", "a\r\nb\r\nc\n");
    w.write("old name.txt", "renamed by hand\nsecond\n");
    w.write("deleted.txt", "x\n");
    w.git(&["add", "-A"]);
    w.git(&["commit", "-q", "-m", "files"]);
    // Partly staged, a rename in the index, a deletion, untracked files, mixed line ends, and
    // a file that is staged and then deleted.
    w.write("partly.txt", "1\nstaged\n3\n4\n5\n");
    w.git(&["add", "partly.txt"]);
    w.write("partly.txt", "1\nstaged\n3\n4\nnot staged\n");
    w.git(&["mv", "old name.txt", "neuer Näme.txt"]);
    fs::remove_file(w.root().join("deleted.txt")).unwrap();
    w.write("crlf.txt", "a\r\nb\nc\r\nno end");
    w.write("new.txt", "untracked\r\n");
    w.write("gone/deep/file.bin", [0u8, 159, 146, 150, 13, 10]);
    w.write("fresh.txt", "staged\n");
    w.git(&["add", "fresh.txt"]);
    fs::remove_file(w.root().join("fresh.txt")).unwrap();
    w.git(&["add", "-N", "new.txt"]);
    w.ok(&["add", "fix"]);
    w
}

#[test]
fn an_undo_puts_back_staged_unstaged_and_untracked_work_to_the_byte() {
    let w = hard();
    let before = w.work();
    let said = w.ok(&["fix", "fmt"]);
    assert!(said.contains("changed what is staged"), "{said}");
    let after = w.work();
    assert_ne!(after, before);
    assert!(w.root().join("made.txt").exists() && !w.root().join("gone").exists());
    let said = w.ok(&["fix", "--undo"]);
    assert!(said.contains("what was staged"), "{said}");
    assert_eq!(w.work(), before);
    w.ok(&["fix", "--undo"]);
    assert_eq!(w.work(), after);
    w.ok(&["fix", "--undo"]);
    assert_eq!(w.work(), before);
}

#[test]
fn a_fix_that_was_cut_short_can_be_undone() {
    let w = hard();
    let before = w.work();
    w.crash("fix", &["fix", "fmt"]);
    assert_ne!(w.work(), before);
    // Nothing that would lose the way back goes on.
    let said = w.exits(1, &["fix", "fmt"]);
    assert!(
        said.contains("`preci fix --undo`") && said.contains("`preci fix --keep`"),
        "{said}"
    );
    let said = w.exits(1, &["remove", "fix"]);
    assert!(said.contains("`preci fix --undo`"), "{said}");
    // What came after the crash looks like the fix, so an undo names it all and waits for a yes.
    let middle = w.work();
    let said = w.exits(1, &["fix", "--undo"]);
    assert!(said.contains("a.txt") && said.contains("--force"), "{said}");
    assert_eq!(w.work(), middle);
    w.ok(&["fix", "--undo", "--force"]);
    assert_eq!(w.work(), before);
    // The saved copy of what went out is the only one, until somebody gives it up.
    let said = w.exits(1, &["fix", "fmt"]);
    assert!(said.contains("`preci fix --keep`"), "{said}");
    w.ok(&["fix", "--keep"]);
    w.ok(&["fix", "fmt"]);
}

#[test]
fn an_undo_that_was_cut_short_goes_on() {
    let w = hard();
    let before = w.work();
    w.ok(&["fix", "fmt"]);
    let after = w.work();
    w.crash("undo", &["fix", "--undo"]);
    let middle = w.work();
    assert!(middle != before && middle != after);
    let said = w.exits(1, &["fix", "fmt"]);
    assert!(said.contains("`preci fix --undo`"), "{said}");
    // It goes on without `--force`: this undo was already asked for.
    w.ok(&["fix", "--undo"]);
    assert_eq!(w.work(), before);
    w.ok(&["fix", "--undo"]);
    assert_eq!(w.work(), after);
}

#[test]
fn keep_accepts_a_fix_that_was_cut_short() {
    let w = World::new(&write_good());
    w.exits(1, &["fix", "--keep"]);
    w.crash("fix", &["fix", "fmt"]);
    w.ok(&["fix", "--keep"]);
    assert_eq!(w.read("a.txt").unwrap(), GOOD);
    // Nobody knows by now what of this the fix did, so an undo names it first.
    let said = w.exits(1, &["fix", "--undo"]);
    assert!(said.contains("a.txt"), "{said}");
    w.ok(&["fix", "--undo", "--force"]);
    assert_eq!(w.read("a.txt").unwrap(), BAD);
}

#[test]
fn an_undo_does_not_replace_later_work_unless_told() {
    let w = World::new(&write_good());
    w.ok(&["fix", "fmt"]);
    w.write("a.txt", "mine\n");
    w.write("other.txt", "not touched by the fix\n");
    let said = w.exits(1, &["fix", "--undo"]);
    assert!(said.contains("a.txt") && said.contains("--force"), "{said}");
    assert_eq!(w.read("a.txt").unwrap(), "mine\n");
    w.ok(&["fix", "--undo", "--force"]);
    assert_eq!(w.read("a.txt").unwrap(), BAD);
    assert!(w.root().join("other.txt").exists());
    w.ok(&["fix", "--undo"]);
    assert_eq!(w.read("a.txt").unwrap(), "mine\n");
}

#[test]
fn an_undo_on_another_commit_says_how_to_get_back() {
    let w = World::new(&write_good());
    let was = w.git(&["rev-parse", "HEAD"]).trim().to_string();
    w.ok(&["fix", "fmt"]);
    w.git(&["commit", "-q", "-a", "-m", "fixed"]);
    let said = w.exits(1, &["fix", "--undo"]);
    assert!(
        said.contains(&format!("`git reset --soft {was}`")),
        "{said}"
    );
    assert_eq!(w.read("a.txt").unwrap(), GOOD);
}

#[test]
fn a_file_that_the_fix_stops_ignoring_is_not_taken_for_new() {
    let ignore = format!(
        "[\"{}\", --write-file, .gitignore, --from, good.txt]",
        tool()
    );
    let w = World::new(&ignore);
    w.write(".gitignore", "secret/\nlocal.env\n");
    w.write("secret/key", "k");
    w.write("local.env", "e");
    w.git(&["add", ".gitignore"]);
    w.git(&["commit", "-q", "-m", "ignore"]);
    let before = w.work();
    w.exits(1, &["fix", "fmt"]);
    w.ok(&["fix", "--undo"]);
    assert_eq!(w.work(), before);
}

#[test]
fn a_fix_that_touches_an_assertion_or_a_ci_file_is_named_and_blocks() {
    for (file, bad, good) in [
        (
            "sum.test.js",
            "test('s', () => { expect(sum(1, 2)).toBe(3) })\n",
            "test('s', () => { expect(sum(1, 2)).toBe(4) })\n",
        ),
        (".github/workflows/ci.yml", "on: push\n", "on: never\n"),
    ] {
        let tool = tool();
        let w = World::without_part("[x]");
        w.write("good.txt", good);
        w.write(file, bad);
        w.write(
            ".preci.yml",
            yml(&format!(
                "[\"{tool}\", --write-file, {file}, --from, good.txt]"
            ))
            .replace(", a.txt]", &format!(", {file}]")),
        );
        w.git(&["add", "-A"]);
        w.git(&["commit", "-q", "-m", "x"]);
        w.ok(&["add", "fix"]);
        let said = w.exits(2, &["fix", "fmt"]);
        assert!(
            said.contains("changed a test or a protected file") && said.contains(file),
            "{said}"
        );
        w.ok(&["fix", "--undo"]);
        assert_eq!(w.read(file).unwrap(), bad);
    }
}

#[test]
fn a_push_never_starts_a_fix() {
    let w = World::new(&write_good());
    let mut child = w
        .command(&["hook", "git", "pre-push", "origin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let head = w.git(&["rev-parse", "HEAD"]);
    let refs = format!(
        "refs/heads/main {} refs/heads/main {}\n",
        head.trim(),
        "0".repeat(40)
    );
    child
        .stdin
        .take()
        .unwrap()
        .write_all(refs.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    assert!(text(&out).contains("preci fix fmt"), "{}", text(&out));
    assert_eq!(w.read("a.txt").unwrap(), BAD);
    assert!(!w.saved().exists());
}

#[test]
fn a_fix_that_cannot_start_or_is_not_known_says_so() {
    let w = World::new("[preci-no-such-program]");
    let said = w.exits(1, &["fix", "fmt"]);
    assert!(said.contains("could not start"), "{said}");
    let said = w.exits(1, &["fix", "other"]);
    assert!(
        said.contains("no fix for the check `other`") && said.contains("`preci fix fmt`"),
        "{said}"
    );
    let said = w.exits(1, &["fix", "nope"]);
    assert!(said.contains("no check `nope`"), "{said}");
    let said = w.exits(1, &["fix", "--undo"]);
    assert!(said.contains("no fix to undo"), "{said}");
}

/// The part is on, and the only check is `fmt` with these lines.
fn with_check(lines: &str) -> World {
    let w = World::without_part("[x]");
    let lines = lines.replace("TOOL", &format!("\"{}\"", tool()));
    w.write(
        ".preci.yml",
        format!("version: 1\nchecks:\n  fmt:\n{lines}"),
    );
    w.git(&["add", "-A"]);
    w.git(&["commit", "-q", "-m", "check"]);
    w.ok(&["add", "fix"]);
    w
}

#[test]
fn a_check_without_a_result_offers_no_fix() {
    let fix = "    fix: [TOOL, --write-file, a.txt, --from, good.txt]\n";
    for run in [
        "    memory: 60MB\n    run: [TOOL, --allocate-mb, \"300\", --sleep-ms, \"2000\"]\n",
        "    run: [preci-no-such-program]\n",
    ] {
        let w = with_check(&format!("{run}{fix}"));
        for args in [&["run", "--agent"][..], &["run"]] {
            let said = w.exits(1, args);
            assert!(!said.contains("preci fix"), "{said}");
        }
        // Without a name it repairs what failed, and nothing did.
        let said = w.exits(1, &["fix"]);
        assert!(
            said.contains("no result for fmt") && said.contains("`preci run`"),
            "{said}"
        );
        assert_eq!(w.read("a.txt").unwrap(), BAD);
        let said = w.exits(1, &["fix", "--undo"]);
        assert!(said.contains("no fix to undo"), "{said}");
    }
}

#[test]
fn a_fix_that_runs_out_of_memory_says_so_and_can_be_undone() {
    let w = with_check(
        "    memory: 60MB\n    run: [git, diff, --no-index, --exit-code, good.txt, a.txt]\n    fix: [TOOL, --write-file, a.txt, --from, good.txt, --allocate-mb, \"300\", --sleep-ms, \"2000\"]\n",
    );
    let before = w.work();
    let said = w.exits(1, &["fix", "fmt"]);
    assert!(
        said.contains("the fix of fmt") && said.contains("its own limit of 60 MB"),
        "{said}"
    );
    if w.work() != before {
        w.ok(&["fix", "--undo"]);
    }
    assert_eq!(w.work(), before);
}

#[test]
fn removing_the_part_leaves_nothing_behind() {
    let w = World::new(&write_good());
    w.ok(&["fix", "fmt"]);
    assert!(w.saved().exists());
    w.ok(&["remove", "fix"]);
    assert!(!w.saved().exists());
    assert!(!w.cfg.path().join("preci/settings.toml").exists());
    assert_eq!(w.read("a.txt").unwrap(), GOOD);
    w.write("a.txt", BAD);
    let said = w.exits(1, &["run", "--agent"]);
    assert!(!said.contains("preci fix"), "{said}");
}
