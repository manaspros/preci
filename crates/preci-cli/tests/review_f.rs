//! Independent check of the client's fixes for review D. The clone and the org are those of
//! `verify.rs`.
#![cfg(debug_assertions)]

#[path = "../../preci-client/tests/support/mod.rs"]
mod support;

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::Instant;

use preci_attest::dsse::Envelope;
use preci_attest::keys::{PublicKey, SecretKey};
use preci_attest::statement::{RunResult, RunStatement, open_run};
use preci_testkit::{fake_tool_path, preci_command, sandboxed};
use support::{Fake, bundle};
use tempfile::TempDir;

const AGENT_ENV: [&str; 5] = [
    "CLAUDECODE",
    "CODEX_SANDBOX",
    "CURSOR_AGENT",
    "COPILOT_AGENT",
    "PRECI_HUMAN",
];

const GITHUB: &str = "https://github.com/acme/web.git";

fn quoted(path: &Path) -> String {
    serde_json::to_string(&path.to_string_lossy().replace('\\', "/")).unwrap()
}

fn tool() -> String {
    quoted(&fake_tool_path())
}

/// `[fake-tool, <args>]`, where `args` is the rest of a YAML list.
fn run(args: &str) -> String {
    format!("[{}, {args}]", tool())
}

/// `  <name>: { run: [fake-tool, <args>]<extra> }`
fn check_with(name: &str, args: &str, extra: &str) -> String {
    format!("  {name}: {{ run: {}{extra} }}\n", run(args))
}

fn check(name: &str, exit: i32) -> String {
    check_with(name, &format!("--exit, \"{exit}\""), "")
}

fn enforced(checks: &str) -> String {
    format!("stage: enforce\nmode: block\nguard: warn\nchecks:\n{checks}")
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
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {}", text(&out));
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// A clone on branch `feature`, one commit ahead of `main`, whose remote is a bare repo.
struct Clone {
    dir: TempDir,
    remote: TempDir,
}

impl Clone {
    fn new(preci_yml: &str) -> Clone {
        let c = Clone {
            dir: tempfile::tempdir().unwrap(),
            remote: tempfile::tempdir().unwrap(),
        };
        git(c.remote.path(), &["init", "-q", "--bare", "-b", "main"]);
        let p = c.path();
        git(p, &["init", "-q", "-b", "main"]);
        git(p, &["config", "core.autocrlf", "false"]);
        git(p, &["remote", "add", "origin", GITHUB]);
        let bare = c.remote.path().to_string_lossy().replace('\\', "/");
        git(p, &["config", &format!("url.{bare}.insteadOf"), GITHUB]);
        c.write("README.md", "hello\n");
        c.write(".gitignore", "*.ignored\n");
        c.write(".preci.yml", preci_yml);
        c.commit();
        git(p, &["push", "-q", "origin", "main"]);
        git(p, &["checkout", "-q", "-b", "feature"]);
        c.write("feature.txt", "one\n");
        c.commit();
        c
    }

    fn path(&self) -> &Path {
        self.dir.path()
    }

    fn write(&self, name: &str, text: &str) {
        std::fs::write(self.path().join(name), text).unwrap();
    }

    fn commit(&self) {
        git(self.path(), &["add", "-A"]);
        git(self.path(), &["commit", "-q", "-m", "x"]);
    }

    fn push(&self) {
        git(self.path(), &["push", "-q", "--force", "origin", "feature"]);
    }

    fn preci(&self, args: &[&str]) -> Command {
        let mut cmd = preci_command();
        cmd.current_dir(self.path())
            .args(args)
            .stdin(Stdio::null())
            .env("PRECI_TEST_POLL_MS", "50")
            .env_remove("PRECI_TEST_APPROVE_CODE");
        for name in AGENT_ENV {
            cmd.env_remove(name);
        }
        cmd
    }

    #[track_caller]
    fn approved(&self) {
        let out = self
            .preci(&["approve", "policy"])
            .env("PRECI_TEST_APPROVE_CODE", "amber-fern")
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", preci_testkit::told(&out));
    }

    /// `preci verify <args>`, which must end with `code`.
    #[track_caller]
    fn verify(&self, code: i32, args: &[&str]) -> String {
        let out = self.preci(&["verify"]).args(args).output().unwrap();
        let said = text(&out);
        assert_eq!(out.status.code(), Some(code), "{said}");
        said
    }

    /// The folders verified runs work in.
    fn worktrees(&self) -> Vec<PathBuf> {
        let folders = |dir: PathBuf| {
            let entries = std::fs::read_dir(dir).into_iter().flatten();
            entries.map(|e| e.unwrap().path()).filter(|p| p.is_dir())
        };
        // The config folder that `preci_command` gives to every command of this test.
        let cmd = preci_command();
        let (_, dir) = cmd
            .get_envs()
            .find(|(name, _)| *name == "PRECI_CONFIG_DIR")
            .unwrap();
        folders(Path::new(dir.unwrap()).join("preci/trees"))
            .flat_map(folders)
            .collect()
    }
}

struct Org {
    fake: Fake,
    signer: SecretKey,
}

impl Org {
    fn new() -> Org {
        let org = Org {
            fake: Fake::start(),
            signer: SecretKey::generate(),
        };
        org.fake.with(|d| d.enroll_token = Some("once".into()));
        let out = preci_command()
            .args(["login", &org.fake.url, "--enroll-token", "once"])
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", preci_testkit::told(&out));
        org
    }

    fn block(&self) -> String {
        format!(
            "org: {{ server: \"{}\", bundle_keys: [\"{}\"] }}\n",
            self.fake.url,
            self.signer.public()
        )
    }

    /// Everything that was submitted, with its signature checked.
    fn submitted(&self) -> Vec<RunStatement> {
        let (sent, key) = self
            .fake
            .with(|d| (d.submitted.clone(), d.device_key.clone().unwrap()));
        let key = PublicKey::parse(&key).unwrap();
        sent.iter()
            .map(|body| {
                let env: Envelope = serde_json::from_value(body["envelope"].clone()).unwrap();
                open_run(&env, &key).unwrap()
            })
            .collect()
    }

    #[track_caller]
    fn last(&self) -> RunStatement {
        self.submitted().pop().expect("a submitted result")
    }
}

// ---- in a repo with checks of its own ---------------------------------------------------------

/// A clone whose own `.preci.yml` adds `rest`, under a policy with one passing check.
fn repo_with(rest: &str) -> (Org, Clone) {
    let org = Org::new();
    let yml = format!(
        "name: acme\nallow: [[{}], [git], [node], [python]]\n{}",
        tool(),
        enforced(&check("org", 0))
    );
    org.fake
        .publish(bundle(1, &[("org.yml", &yml)], &org.signer));
    let c = Clone::new(&format!("{}{rest}", org.block()));
    c.approved();
    (org, c)
}

/// A clone with these files on top, committed and pushed.
fn with_files(rest: &str, files: &[(&str, &str)]) -> (Org, Clone) {
    let (org, c) = repo_with(rest);
    for (name, text) in files {
        c.write(name, text);
    }
    c.commit();
    c.push();
    (org, c)
}

// ---- open findings: each states what should hold and fails today -------------------------------

/// `scripts/setup.sh` with `pip install a b` that loses the `b` is the usual form of this. `setup`
/// runs again, in the same package folder, and nothing takes `b` out of it.
#[test]
fn f1_a_package_that_setup_no_longer_installs_is_gone() {
    let (org, c) = with_files(
        "setup: [[node, install.js]]\nchecks: { unit: { run: [node, test.js] } }\n",
        &[
            (
                "install.js",
                "const fs = require('fs')\nfs.mkdirSync('node_modules', { recursive: true })\nfor (const p of ['a', 'b']) fs.writeFileSync(`node_modules/${p}.js`, '')\n",
            ),
            ("test.js", "require('a')\nrequire('b')\n"),
        ],
    );
    c.verify(0, &[]);
    let script = std::fs::read_to_string(c.path().join("install.js")).unwrap();
    c.write("install.js", &script.replace("['a', 'b']", "['a']"));
    c.commit();
    c.push();
    let fresh = c.preci(&["verify", "--no-submit", "--fresh"]).output();
    assert_eq!(fresh.unwrap().status.code(), Some(1), "it is broken");
    // The state after the first commit again, as a developer has it.
    git(c.path(), &["checkout", "-q", "HEAD~1"]);
    c.verify(0, &["--no-submit", "--fresh"]);
    git(c.path(), &["checkout", "-q", "feature"]);
    c.preci(&["verify"]).output().unwrap();
    assert_eq!(org.last().predicate.result, RunResult::Failed);
}

/// A build that writes into a package folder, as monorepos do with `node_modules/@app/lib`.
#[test]
fn f1_what_a_check_built_in_a_package_folder_is_gone() {
    let (org, c) = with_files(
        "checks:\n  build: { run: [node, build.js] }\n  unit: { run: [node, test.js], depends_on: [build] }\n",
        &[
            (
                "build.js",
                "const fs = require('fs')\nfs.mkdirSync('node_modules', { recursive: true })\nif (fs.existsSync('lib.js')) fs.copyFileSync('lib.js', 'node_modules/lib.js')\n",
            ),
            ("lib.js", ""),
            ("test.js", "require('lib')\n"),
        ],
    );
    c.verify(0, &[]);
    std::fs::remove_file(c.path().join("lib.js")).unwrap();
    c.commit();
    c.push();
    c.preci(&["verify"]).output().unwrap();
    assert_eq!(org.last().predicate.result, RunResult::Failed);
}

/// What a git that was killed while it wrote an index leaves behind.
#[test]
fn f4_a_leftover_index_lock_does_not_stop_verified_runs() {
    let (_org, c) = repo_with("");
    c.verify(0, &["--no-submit"]);
    // Spelled as preci does.
    let tree = std::path::absolute(c.worktrees().remove(0)).unwrap();
    let name = {
        use sha2::{Digest, Sha256};
        hex::encode(Sha256::digest(tree.to_string_lossy().as_bytes()))
    };
    let trees = tree.parent().unwrap().parent().unwrap();
    let lock = trees.join(format!("{}.index.lock", &name[..16]));
    std::fs::write(&lock, "").unwrap();
    let out = c.preci(&["verify", "--no-submit"]).output().unwrap();
    println!("{}", text(&out));
    let fresh = c.preci(&["verify", "--no-submit", "--fresh"]).output();
    println!("--fresh: {}", text(&fresh.unwrap()));
    println!("clean: {}", text(&c.preci(&["clean"]).output().unwrap()));
    assert_eq!(out.status.code(), Some(0));
}

/// Not a check: how long a verified run takes with and without `setup_inputs`. Needs the network once.
#[test]
#[ignore = "a measurement: run it by name with --nocapture"]
fn f_time_of_setup_inputs() {
    let package = r#"{"name":"x","version":"1.0.0","private":true,"devDependencies":{"typescript":"5.6.3","eslint":"9.15.0","jest":"29.7.0"}}"#;
    for inputs in ["", "setup_inputs: [package.json, package-lock.json]\n"] {
        let org = Org::new();
        org.fake.publish(bundle(
            1,
            &[(
                "org.yml",
                &format!(
                    "name: acme\nallow: [[npm], [node]]\nsetup: [[npm, ci, --no-audit, --no-fund]]\n{inputs}stage: enforce\nchecks:\n  t: {{ run: [node, -e, \"require('typescript')\"] }}\n"
                ),
            )],
            &org.signer,
        ));
        let c = Clone::new(&org.block());
        c.approved();
        c.write("package.json", package);
        c.write(".gitignore", "node_modules/\n");
        let npm = if cfg!(windows) { "npm.cmd" } else { "npm" };
        let lock = sandboxed(npm)
            .args(["install", "--package-lock-only", "--no-audit", "--no-fund"])
            .current_dir(c.path())
            .output()
            .unwrap();
        assert!(lock.status.success(), "{}", preci_testkit::told(&lock));
        c.commit();
        c.push();
        for n in 0..5 {
            c.write("feature.txt", &format!("{n}\n"));
            c.commit();
            let started = Instant::now();
            c.verify(0, &["--no-submit"]);
            println!("{inputs:?} run {n}: {:?}", started.elapsed());
        }
    }
}
