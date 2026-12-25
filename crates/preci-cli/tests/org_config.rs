//! Repos that belong to an org: which checks run, how the result is labelled, and which commands
//! a person has to approve first. Driven through the real binary against a stand-in server.
//!
//! Approving needs a person at a terminal. Tests that need it done use `PRECI_TEST_APPROVE_CODE`,
//! which only debug builds know.
#![cfg(debug_assertions)]

#[path = "../../preci-client/tests/support/mod.rs"]
mod support;

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use preci_attest::keys::SecretKey;
use preci_testkit::{fake_tool_path, preci_command, sandboxed};
use serde_json::Value;
use support::{Fake, bundle, bundle_until, now};
use tempfile::TempDir;

const AGENT_ENV: [&str; 5] = [
    "CLAUDECODE",
    "CODEX_SANDBOX",
    "CURSOR_AGENT",
    "COPILOT_AGENT",
    "PRECI_HUMAN",
];

fn tool() -> String {
    serde_json::to_string(&fake_tool_path().to_string_lossy().replace('\\', "/")).unwrap()
}

/// `  <name>: { run: [fake-tool, --exit, <code>] }`
fn check(name: &str, exit: i32) -> String {
    format!(
        "  {name}: {{ run: [{}, \"--exit\", \"{exit}\"] }}\n",
        tool()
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
    let text = text(&out);
    assert!(out.status.success(), "git {args:?}: {text}");
    text
}

fn text(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

/// A clone whose `origin/main` holds its committed files. No server is behind the URL.
struct Clone {
    dir: TempDir,
}

impl Clone {
    fn new(url: &str, preci_yml: Option<&str>) -> Clone {
        let c = Clone {
            dir: tempfile::tempdir().unwrap(),
        };
        git(c.path(), &["init", "-q", "-b", "main"]);
        git(c.path(), &["config", "core.autocrlf", "false"]);
        git(c.path(), &["remote", "add", "origin", url]);
        c.write("README.md", "hello\n");
        if let Some(text) = preci_yml {
            c.write(".preci.yml", text);
        }
        c.commit_on_main();
        c
    }

    fn path(&self) -> &Path {
        self.dir.path()
    }

    fn write(&self, name: &str, text: &str) {
        std::fs::write(self.path().join(name), text).unwrap();
    }

    /// Commit everything, as if it had been merged and pulled.
    fn commit_on_main(&self) {
        git(self.path(), &["add", "-A"]);
        git(self.path(), &["commit", "-q", "-m", "x"]);
        git(
            self.path(),
            &["update-ref", "refs/remotes/origin/main", "HEAD"],
        );
    }

    fn preci(&self) -> Command {
        let mut cmd = preci_command();
        cmd.current_dir(self.path());
        for name in AGENT_ENV {
            cmd.env_remove(name);
        }
        cmd.env_remove("PRECI_TEST_APPROVE_CODE");
        cmd
    }

    fn run(&self) -> Output {
        let mut cmd = self.preci();
        cmd.arg("run").env("PRECI_HUMAN", "1");
        cmd.output().unwrap()
    }

    /// The report of a run that must get as far as making one.
    fn report(&self) -> Value {
        let out = self.preci().args(["run", "--json"]).output().unwrap();
        serde_json::from_slice(&out.stdout).unwrap_or_else(|_| panic!("{}", text(&out)))
    }

    fn status(&self) -> Value {
        let out = self.preci().args(["status", "--json"]).output().unwrap();
        serde_json::from_slice(&out.stdout).unwrap_or_else(|_| panic!("{}", text(&out)))
    }

    fn approve(&self) -> Output {
        let mut cmd = self.preci();
        cmd.args(["approve", "policy"])
            .env("PRECI_TEST_APPROVE_CODE", "amber-fern");
        cmd.output().unwrap()
    }

    fn approved(&self) {
        let out = self.approve();
        assert!(out.status.success(), "{}", text(&out));
    }

    fn push_hook(&self) -> Output {
        let payload = serde_json::json!({
            "tool_name": "Bash",
            "tool_input": {"command": "git push"},
            "cwd": self.path(),
        });
        let mut cmd = self.preci();
        cmd.args(["hook", "claude", "pre-tool-use"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd.spawn().unwrap();
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(payload.to_string().as_bytes()).unwrap();
        drop(stdin);
        child.wait_with_output().unwrap()
    }
}

struct Org {
    fake: Fake,
    signer: SecretKey,
}

impl Org {
    /// An org whose server this computer is logged in to.
    fn new() -> Org {
        let org = Org {
            fake: Fake::start(),
            signer: SecretKey::generate(),
        };
        org.log_in();
        org
    }

    fn log_in(&self) {
        self.fake.with(|d| d.enroll_token = Some("once".into()));
        let out = preci_command()
            .args(["login", &self.fake.url, "--enroll-token", "once"])
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", text(&out));
    }

    fn block(&self) -> String {
        self.block_with(&self.signer)
    }

    fn block_with(&self, key: &SecretKey) -> String {
        format!(
            "org: {{ server: \"{}\", bundle_keys: [\"{}\"] }}\n",
            self.fake.url,
            key.public()
        )
    }

    fn repo(&self, name: &str) -> Clone {
        Clone::new(
            &format!("https://github.com/acme/{name}.git"),
            Some(&self.block()),
        )
    }

    /// Release a policy. `rest` is the part of `org.yml` after its name and allow-list.
    fn release(&self, version: u64, rest: &str) {
        self.fake.publish(bundle(
            version,
            &[("org.yml", &org_yml(rest))],
            &self.signer,
        ));
    }
}

fn org_yml(rest: &str) -> String {
    format!("name: acme\nallow: [[{}]]\n{rest}", tool())
}

fn enforced(checks: &str) -> String {
    format!("stage: enforce\nchecks:\n{checks}")
}

fn names(report: &Value) -> Vec<&str> {
    let checks = report["checks"].as_array().unwrap();
    checks.iter().map(|c| c["name"].as_str().unwrap()).collect()
}

/// Nothing was executed: no run left a check log.
fn assert_nothing_ran(c: &Clone) {
    let runs = c.path().join(".git/preci/runs");
    let logs: Vec<PathBuf> = std::fs::read_dir(runs)
        .into_iter()
        .flatten()
        .flatten()
        .flat_map(|run| std::fs::read_dir(run.path()).unwrap().flatten())
        .map(|f| f.path())
        .filter(|p| p.extension().is_some_and(|e| e == "log"))
        .collect();
    assert!(logs.is_empty(), "{logs:?}");
}

fn assert_asks(c: &Clone, command: &str) {
    let out = c.run();
    let said = text(&out);
    assert_eq!(out.status.code(), Some(2), "{said}");
    assert!(said.contains(command), "{said}");
    assert!(said.trim_end().ends_with("preci approve policy"), "{said}");
}

/// The newer command waits, and the checks approved earlier ran instead.
fn assert_runs_the_earlier(c: &Clone) {
    let out = c.run();
    let said = text(&out);
    assert_eq!(out.status.code(), Some(0), "{said}");
    assert!(
        said.contains("newer checks from origin/main wait"),
        "{said}"
    );
    assert!(said.contains("preci approve policy"), "{said}");
    // And the newer command of `a` did not run. The approved one prints one line, finds no `A` and
    // leaves nothing in `sub`.
    let runs = std::fs::read_dir(c.path().join(".git/preci/runs")).unwrap();
    let logs: Vec<String> = runs
        .flatten()
        .filter_map(|run| std::fs::read_to_string(run.path().join("a.log")).ok())
        .collect();
    assert!(!logs.is_empty());
    for log in logs {
        assert_eq!(log.matches("stdout line").count(), 1, "{log}");
        assert!(!log.contains("A=b"), "{log}");
    }
    assert!(!c.path().join("sub/here").exists());
}

// ---- which checks run, and the label --------------------------------------------------------

#[test]
fn org_check_runs_in_both_repos() {
    let org = Org::new();
    org.release(3, &enforced(&check("secrets", 0)));
    for name in ["web", "api"] {
        let c = org.repo(name);
        c.approved();
        let report = c.report();
        assert_eq!(names(&report), ["secrets"]);
        assert_eq!(report["compliance"], "compliant");
        let status = c.status();
        assert_eq!(status["org"]["bundle_version"], 3, "{status}");
        assert_eq!(status["org"]["stage"], "enforce");
        assert_eq!(status["org"]["compliance"], "compliant");
    }
}

#[test]
fn insteadof_remote_keeps_github_name() {
    let org = Org::new();
    let files = [
        ("org.yml", org_yml(&enforced(&check("secrets", 0)))),
        (
            "repos/web.yml",
            format!("checks:\n{}", check("only-web", 0)),
        ),
    ];
    let files: Vec<(&str, &str)> = files.iter().map(|(p, t)| (*p, t.as_str())).collect();
    org.fake.publish(bundle(1, &files, &org.signer));
    let c = Clone::new("git@github.com:Acme/Web.git", Some(&org.block()));
    git(
        c.path(),
        &[
            "config",
            "url.https://mirror.example/other/.insteadOf",
            "git@github.com:Acme/",
        ],
    );
    c.approved();
    assert_eq!(names(&c.report()), ["secrets", "only-web"]);
    assert_eq!(c.status()["org"]["repo"], "github.com/acme/web");
}

#[test]
fn ssh_host_alias_keeps_github_name() {
    let org = Org::new();
    let files = [
        ("org.yml", org_yml(&enforced(&check("secrets", 0)))),
        (
            "repos/web.yml",
            format!("checks:\n{}", check("only-web", 0)),
        ),
    ];
    let files: Vec<(&str, &str)> = files.iter().map(|(p, t)| (*p, t.as_str())).collect();
    org.fake.publish(bundle(1, &files, &org.signer));
    let c = Clone::new("git@github-work:acme/web.git", Some(&org.block()));
    c.approved();
    assert_eq!(names(&c.report()), ["secrets", "only-web"]);
    assert_eq!(c.status()["org"]["repo"], "github.com/acme/web");
}

#[test]
fn status_says_when_a_file_is_for_the_same_path_on_another_host() {
    let org = Org::new();
    let files = [
        ("org.yml", org_yml(&enforced(&check("secrets", 0)))),
        (
            "repos/web.yml",
            format!("checks:\n{}", check("only-web", 0)),
        ),
    ];
    let files: Vec<(&str, &str)> = files.iter().map(|(p, t)| (*p, t.as_str())).collect();
    org.fake.publish(bundle(1, &files, &org.signer));
    for (host, applies) in [("github.com", true), ("gitlab.com", false)] {
        let c = Clone::new(&format!("https://{host}/acme/web.git"), Some(&org.block()));
        c.approved();
        let status = c.status()["org"].to_string();
        assert_eq!(
            !status.contains("repos/web.yml in the org policy is for github.com/acme/web"),
            applies,
            "{status}"
        );
        assert_eq!(names(&c.report()).contains(&"only-web"), applies, "{host}");
    }
}

#[test]
fn local_edit_is_modified() {
    let org = Org::new();
    org.release(1, &enforced(&check("test", 1)));
    let c = org.repo("web");
    c.approved();
    assert_eq!(c.report()["checks"][0]["status"], "failed");

    c.write(
        ".preci.yml",
        &format!("{}guard: warn\nchecks:\n{}", org.block(), check("test", 0)),
    );
    let report = c.report();
    assert_eq!(report["compliance"], "modified");
    assert_eq!(report["checks"][0]["status"], "passed", "the edit runs");
    let said = text(&c.run());
    let note = said
        .lines()
        .find(|l| l.contains("can't be verified"))
        .unwrap_or_else(|| panic!("{said}"));
    assert!(note.ends_with("`preci propose`."), "{note}");
}

#[test]
fn crlf_only_change_is_not_modified() {
    let org = Org::new();
    org.release(1, &enforced(&check("secrets", 0)));
    let c = org.repo("web");
    c.approved();
    c.write(".preci.yml", &org.block().replace('\n', "\r\n"));
    assert_eq!(c.report()["compliance"], "compliant");
}

#[test]
fn older_bundle_is_stale() {
    let org = Org::new();
    org.release(7, &enforced(&check("secrets", 0)));
    let c = org.repo("web");
    c.approved();
    // The server names a newer version, but what it serves can't be used.
    let other = SecretKey::generate();
    org.fake
        .publish(bundle(8, &[("org.yml", &org_yml(""))], &other));
    let report = c.report();
    assert_eq!(report["compliance"], "stale");
    assert_eq!(names(&report), ["secrets"]);
}

#[test]
fn expired_bundle_is_stale() {
    let org = Org::new();
    let yml = org_yml(&enforced(&check("secrets", 0)));
    let files = [("org.yml", yml.as_str())];
    org.fake
        .publish(bundle_until(7, &files, &org.signer, now() - 60));
    let c = org.repo("web");
    c.approved();
    let report = c.report();
    assert_eq!(report["compliance"], "stale");
    assert_eq!(names(&report), ["secrets"], "its checks still run");
}

#[test]
fn key_removed_on_default_branch_stops_working() {
    let org = Org::new();
    org.release(1, &enforced(&check("secrets", 0)));
    let c = org.repo("web");
    c.approved();
    assert_eq!(c.report()["compliance"], "compliant");
    // The branch was made before the key was replaced, and still lists it.
    git(c.path(), &["checkout", "-q", "-b", "feature"]);
    git(c.path(), &["checkout", "-q", "main"]);
    let new_key = SecretKey::generate();
    c.write(
        ".preci.yml",
        &format!("{}checks:\n{}", org.block_with(&new_key), check("own", 0)),
    );
    c.commit_on_main();
    git(c.path(), &["checkout", "-q", "feature"]);
    let out = c.run();
    let said = text(&out);
    assert!(!said.contains("secrets"), "{said}");
    let status = text(&c.preci().arg("status").output().unwrap());
    assert!(status.contains("org policy: none in use"), "{status}");
    assert!(status.contains("not signed by a key"), "{status}");
}

#[test]
fn offline_uses_cached_bundle_and_without_one_is_unknown() {
    let mut org = Org::new();
    org.release(1, &enforced(&check("secrets", 0)));
    let own = format!("{}checks:\n{}", org.block(), check("own", 0));
    let c = Clone::new("https://github.com/acme/web", Some(&own));
    c.approved();
    org.fake.stop();
    let report = c.report();
    assert_eq!(report["compliance"], "compliant");
    assert_eq!(names(&report), ["secrets", "own"]);

    let config = tempfile::tempdir().unwrap();
    let alone = |args: &[&str]| {
        let mut cmd = c.preci();
        cmd.args(args)
            .env("PRECI_CONFIG_DIR", config.path())
            .env("PRECI_TEST_APPROVE_CODE", "amber-fern");
        cmd.output().unwrap()
    };
    let out = alone(&["approve", "policy"]);
    assert!(out.status.success(), "{}", text(&out));
    let out = alone(&["run", "--json"]);
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["compliance"], "unknown");
    assert_eq!(names(&report), ["own"]);
}

#[test]
fn report_stage_warns_enforce_blocks() {
    let org = Org::new();
    let c = org.repo("web");
    org.release(
        1,
        &format!("stage: report\nmode: block\nchecks:\n{}", check("test", 1)),
    );
    c.approved();
    let out = c.push_hook();
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    assert!(text(&out).contains("test"), "{}", text(&out));
    let reported = c.report();

    org.release(
        2,
        &format!("stage: enforce\nmode: block\nchecks:\n{}", check("test", 1)),
    );
    let out = c.push_hook();
    assert_eq!(out.status.code(), Some(2), "{}", text(&out));
    // The server compares hashes, and the `warn` of stage `report` is a local matter.
    assert_eq!(c.report()["config_hash"], reported["config_hash"]);
}

#[test]
fn draft_stage_is_ignored() {
    let org = Org::new();
    org.release(1, &format!("checks:\n{}", check("secrets", 1)));
    let own = format!("{}checks:\n{}", org.block(), check("own", 0));
    let c = Clone::new("https://github.com/acme/web", Some(&own));
    c.approved();
    let report = c.report();
    assert_eq!(names(&report), ["own"]);
    assert_eq!(report["compliance"], "compliant");
}

#[test]
fn a_name_that_no_layer_defines_stops_the_push() {
    let org = Org::new();
    org.release(1, &enforced(&check("secrets", 0)));
    let own = |dep: &str| {
        format!(
            "{}checks:\n  own: {{ run: [{}], depends_on: [{dep}] }}\n",
            org.block(),
            tool()
        )
    };
    let c = Clone::new("https://github.com/acme/web", Some(&own("secrets")));
    c.approved();
    assert_eq!(names(&c.report()), ["secrets", "own"]);

    let c = Clone::new("https://github.com/acme/api", Some(&own("ghost")));
    let out = c.push_hook();
    assert_eq!(out.status.code(), Some(2), "{}", text(&out));
    assert!(text(&out).contains("`ghost`"), "{}", text(&out));
    let out = c.run();
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    assert!(!text(&out).contains("panicked"), "{}", text(&out));
}

#[test]
fn org_protected_files_are_guarded() {
    let org = Org::new();
    let rest = format!(
        "guard: block\nprotected: [\"LICENSE\"]\n{}",
        enforced(&check("ok", 0))
    );
    org.release(1, &rest);
    let c = org.repo("web");
    c.approved();
    assert!(c.report()["guard"].as_array().unwrap().is_empty());
    c.write("LICENSE", "mine\n");
    git(c.path(), &["add", "-A"]);
    let report = c.report();
    assert_eq!(report["guard"][0]["file"], "LICENSE", "{report}");
}

// ---- approval -------------------------------------------------------------------------------

#[test]
fn new_commands_need_approval() {
    let org = Org::new();
    org.release(
        1,
        &format!(
            "setup: [[{}, \"--echo-args\"]]\n{}",
            tool(),
            enforced(&check("secrets", 0))
        ),
    );
    let c = org.repo("web");
    assert_asks(&c, "--exit 0");
    assert_asks(&c, "--echo-args");
    assert_nothing_ran(&c);
    c.approved();
    assert_eq!(c.run().status.code(), Some(0));
}

#[test]
fn org_commands_ask_on_first_sight() {
    let org = Org::new();
    // Also those that only the repo's own file defines.
    org.release(1, "stage: enforce\n");
    let own = format!("{}checks:\n{}", org.block(), check("own", 0));
    let c = Clone::new("https://github.com/acme/web", Some(&own));
    assert_asks(&c, "--exit 0");
    assert_nothing_ran(&c);
}

#[test]
fn approval_needs_a_terminal_and_code() {
    let org = Org::new();
    org.release(1, &enforced(&check("secrets", 0)));
    let c = org.repo("web");
    let mut cmd = c.preci();
    cmd.args(["approve", "policy"]).stdin(Stdio::null());
    let out = cmd.output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(
        text(&out).trim_end(),
        "preci approve needs a person's yes. In Claude Code, call the MCP tool preci_waiting, then preci_approve: the person is asked there. If those tools are missing, `preci add claude` connects them, after the person agreed to that. Everywhere else, a person runs this in a terminal of their own: preci approve policy"
    );
    assert_asks(&c, "--exit 0");

    // With the code, it shows what it approves first.
    let out = c.approve();
    let said = text(&out);
    assert!(said.contains("--exit 0"), "{said}");
    assert!(said.contains("type this code: amber-fern"), "{said}");
    assert_eq!(c.run().status.code(), Some(0));
}

#[test]
fn agent_cannot_approve() {
    let org = Org::new();
    org.release(1, &enforced(&check("secrets", 0)));
    let c = org.repo("web");
    let with_ci = |ci| preci_core::agent::variables().map(move |name| (name, ci));
    for (name, ci) in with_ci("").chain(with_ci("true")) {
        let mut cmd = c.preci();
        cmd.env("CI", ci);
        // Even one that knows the code.
        cmd.args(["approve", "policy"])
            .env(name, "1")
            .env("PRECI_TEST_APPROVE_CODE", "amber-fern");
        let out = cmd.output().unwrap();
        assert_eq!(out.status.code(), Some(1), "{name}: {}", text(&out));
        let said = text(&out);
        assert!(said.contains("needs a person's yes"), "{said}");
        assert!(said.contains(&format!("{name} is set")), "{said}");
        assert!(
            said.trim_end().ends_with(": preci approve policy"),
            "{said}"
        );
    }
    assert_asks(&c, "--exit 0");
}

#[test]
fn approval_covers_only_shown_commands() {
    let org = Org::new();
    let c = org.repo("web");
    org.release(1, &enforced(&check("one", 0)));
    c.approved();
    assert_eq!(c.run().status.code(), Some(0));
    let two = format!(
        "{}  two: {{ run: [{}, \"--stdout-lines\", \"2\"] }}\n",
        check("one", 0),
        tool()
    );
    org.release(2, &enforced(&two));
    assert_asks(&c, "(new) ");
    assert_asks(&c, "--stdout-lines 2");
    c.approved();
    assert_eq!(c.run().status.code(), Some(0));
}

#[test]
fn approval_in_one_repo_does_not_cover_another() {
    let org = Org::new();
    org.release(1, &enforced(&check("secrets", 0)));
    let (web, api) = (org.repo("web"), org.repo("api"));
    web.approved();
    assert_eq!(web.run().status.code(), Some(0));
    assert_asks(&api, "--exit 0");
}

#[test]
fn changed_timeout_does_not_ask() {
    let org = Org::new();
    let c = org.repo("web");
    org.release(1, &enforced(&check("secrets", 0)));
    c.approved();
    let slower = format!(
        "  secrets: {{ run: [{}, \"--exit\", \"0\"], timeout: 9m, required: false }}\n",
        tool()
    );
    org.release(2, &enforced(&slower));
    assert_eq!(c.run().status.code(), Some(0));
}

fn trust_file() -> PathBuf {
    // The folder that `preci_command` gives to every command of this test.
    let cmd = preci_command();
    let (_, dir) = cmd
        .get_envs()
        .find(|(name, _)| *name == "PRECI_CONFIG_DIR")
        .unwrap();
    Path::new(dir.unwrap()).join("preci/trusted-commands.json")
}

#[test]
fn edited_trust_file_entry_is_ignored() {
    let org = Org::new();
    org.release(1, &enforced(&check("secrets", 0)));
    let c = org.repo("web");
    c.approved();
    let good = std::fs::read_to_string(trust_file()).unwrap();
    let mut wrong: Value = serde_json::from_str(&good).unwrap();
    let repos = wrong["repos"].as_object_mut().unwrap();
    let entries = repos.values_mut().next().unwrap().as_object_mut().unwrap();
    let entry = entries.values_mut().next().unwrap();
    entry["commands"][0]["run"][2] = "1".into();
    let wrong_content = wrong.to_string();
    let repos = wrong["repos"].as_object_mut().unwrap();
    for entry in repos
        .values_mut()
        .next()
        .unwrap()
        .as_object_mut()
        .unwrap()
        .values_mut()
    {
        *entry = "yes".into();
    }
    for text in [wrong_content, wrong.to_string(), "{ oops".into()] {
        std::fs::write(trust_file(), text).unwrap();
        assert_asks(&c, "--exit 0");
    }
    std::fs::write(trust_file(), good).unwrap();
    assert_eq!(c.run().status.code(), Some(0));
}

#[test]
fn a_damaged_trust_file_does_not_make_a_new_baseline() {
    let yml = |arg: &str| {
        format!(
            "checks:\n  a: {{ run: [{}, \"--stdout-lines\", \"{arg}\"] }}\n",
            tool()
        )
    };
    let c = Clone::new("https://github.com/me/app", Some(&yml("1")));
    assert_eq!(c.run().status.code(), Some(0));
    std::fs::write(trust_file(), "{ oops").unwrap();
    assert_asks(&c, "--stdout-lines 1");
    // Repairing it for one repo leaves the others without an entry: they are asked, too.
    c.approved();
    assert_eq!(c.run().status.code(), Some(0));
    let other = Clone::new("https://github.com/me/other", Some(&yml("2")));
    assert_asks(&other, "--stdout-lines 2");
}

#[test]
fn changed_base_config_needs_approval() {
    let yml = |extra: &str, arg: &str, setup: &str| {
        format!(
            "{setup}checks:\n  a: {{ run: [{}, \"--stdout-lines\", \"{arg}\", \"--print-env\", \"A\", \"--touch-file\", \"here\"]{extra} }}\n",
            tool()
        )
    };
    for changed in [
        yml("", "2", ""),
        yml(", env: { A: b }", "1", ""),
        yml(", cwd: sub", "1", ""),
        yml("", "1", "setup: [npm ci]\n"),
        format!("checks:\n  a: {{ run: {}, shell: true }}\n", tool()),
    ] {
        let c = Clone::new("https://github.com/me/app", Some(&yml("", "1", "")));
        std::fs::create_dir(c.path().join("sub")).unwrap();
        assert_eq!(c.run().status.code(), Some(0));
        std::fs::remove_dir_all(c.path().join(".git/preci/runs")).unwrap();
        c.write(".preci.yml", &changed);
        c.commit_on_main();
        assert_runs_the_earlier(&c);
        c.approved();
        let out = c.run();
        assert_ne!(out.status.code(), Some(2), "{}", text(&out));
    }
}

#[test]
fn own_commits_ask_only_when_there_is_a_remote() {
    for remote in [false, true] {
        let first = format!("checks:\n{}", check("a", 0));
        let c = Clone::new("https://github.com/me/app", Some(&first));
        git(c.path(), &["update-ref", "-d", "refs/remotes/origin/main"]);
        if !remote {
            git(c.path(), &["remote", "remove", "origin"]);
        }
        assert_eq!(c.run().status.code(), Some(0));
        c.write(
            ".preci.yml",
            &format!("checks:\n{}{}", check("a", 0), check("b", 0)),
        );
        git(c.path(), &["commit", "-q", "-am", "mine"]);
        if remote {
            // Never fetched, but a pull may have brought the commit.
            c.write(
                ".preci.yml",
                &format!("checks:\n  a: {{ run: [{}, \"--echo-args\"] }}\n", tool()),
            );
            git(c.path(), &["commit", "-q", "-am", "pulled"]);
            assert_asks(&c, "--echo-args");
        } else {
            assert_eq!(c.run().status.code(), Some(0));
        }
    }
}

#[test]
fn first_base_config_is_the_baseline() {
    let c = Clone::new(
        "https://github.com/me/app",
        Some(&format!("checks:\n{}", check("a", 0))),
    );
    let out = c.run();
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    let saved = std::fs::read_to_string(trust_file()).unwrap();
    assert!(saved.contains("baseline"), "{saved}");
    // Looking at the status records nothing.
    std::fs::remove_file(trust_file()).unwrap();
    c.preci().arg("status").output().unwrap();
    assert!(!trust_file().exists());
}

#[test]
fn an_edit_in_the_working_copy_does_not_ask() {
    let c = Clone::new(
        "https://github.com/me/app",
        Some(&format!("checks:\n{}", check("a", 0))),
    );
    assert_eq!(c.run().status.code(), Some(0));
    c.write(
        ".preci.yml",
        &format!("guard: warn\nchecks:\n{}", check("a", 1)),
    );
    let out = c.run();
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
}

#[test]
fn a_local_repair_of_a_broken_base_config_still_asks() {
    let yml = |arg: &str, glob: &str| {
        format!(
            "guard: warn\nchecks:\n  a: {{ run: [{}, \"--stdout-lines\", \"{arg}\"], paths: [\"{glob}\"] }}\n",
            tool()
        )
    };
    let c = Clone::new("https://github.com/me/app", Some(&yml("1", "**")));
    assert_eq!(c.run().status.code(), Some(0));
    // A pull brings another command, in a file that can't be used.
    c.write(".preci.yml", &yml("2", "src/{a"));
    c.commit_on_main();
    std::fs::remove_dir_all(c.path().join(".git/preci/runs")).unwrap();
    assert!(text(&c.run()).contains("not a valid glob"));
    c.write(".preci.yml", &yml("2", "**"));
    assert_runs_the_earlier(&c);
    // A repair of the glob alone brings no new command.
    c.write(".preci.yml", &yml("1", "**"));
    let out = c.run();
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
}

/// Move the git folder of `c` away, so that only `GIT_DIR` and `GIT_WORK_TREE` name the repo.
fn split(c: &Clone) -> (TempDir, [(&'static str, PathBuf); 2]) {
    let away = tempfile::tempdir().unwrap();
    let store = away.path().join("store");
    std::fs::rename(c.path().join(".git"), &store).unwrap();
    let envs = [
        ("GIT_DIR", store),
        ("GIT_WORK_TREE", c.path().to_path_buf()),
    ];
    (away, envs)
}

#[test]
fn a_repo_named_by_git_dir_keeps_its_org_and_its_approval() {
    let org = Org::new();
    org.release(1, &enforced(&check("secrets", 0)));
    let c = org.repo("web");
    // The working copy names other keys, or no org at all. Neither counts.
    for local in [
        org.block_with(&SecretKey::generate()),
        format!("checks:\n{}", check("own", 0)),
    ] {
        c.write(".preci.yml", &local);
        let (away, envs) = split(&c);
        let preci = |args: &[&str]| {
            let mut cmd = c.preci();
            cmd.current_dir(away.path())
                .args(args)
                .envs(envs.clone())
                .stdin(Stdio::null());
            cmd
        };
        let runs = away.path().join("store/preci/runs");
        for (args, exit) in [
            (&["run", "--agent"][..], 2),
            (&["hook", "git", "pre-push", "origin", "url"][..], 1),
        ] {
            let out = preci(args).output().unwrap();
            let said = text(&out);
            assert_eq!(out.status.code(), Some(exit), "{args:?}: {said}");
            assert!(said.contains("--exit 0"), "{args:?}: {said}");
            assert!(said.contains("the org policy (version 1)"), "{said}");
            assert!(said.trim_end().ends_with("preci approve policy"), "{said}");
            assert!(!runs.exists(), "{args:?}: something ran");
        }

        let out = preci(&["approve", "policy"])
            .env("PRECI_TEST_APPROVE_CODE", "amber-fern")
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", text(&out));
        let out = preci(&["run", "--json"]).output().unwrap();
        let report: Value =
            serde_json::from_slice(&out.stdout).unwrap_or_else(|_| panic!("{}", text(&out)));
        assert!(names(&report).contains(&"secrets"), "{report}");

        // Back to one folder, with nothing approved, for the next round.
        std::fs::remove_dir_all(away.path().join("store/preci")).unwrap();
        std::fs::rename(away.path().join("store"), c.path().join(".git")).unwrap();
        std::fs::remove_file(trust_file()).unwrap();
    }
}

#[test]
fn own_commits_do_not_ask_in_a_repo_named_by_git_dir() {
    let c = Clone::new(
        "https://github.com/me/app",
        Some(&format!("checks:\n{}", check("a", 0))),
    );
    git(c.path(), &["update-ref", "-d", "refs/remotes/origin/main"]);
    git(c.path(), &["remote", "remove", "origin"]);
    let (_away, envs) = split(&c);
    let run = || c.preci().arg("run").envs(envs.clone()).output().unwrap();
    assert_eq!(run().status.code(), Some(0));
    c.write(
        ".preci.yml",
        &format!("checks:\n  a: {{ run: [{}, \"--echo-args\"] }}\n", tool()),
    );
    let (store, files) = (envs[0].1.to_str().unwrap(), envs[1].1.to_str().unwrap());
    git(
        c.path(),
        &[
            "--git-dir",
            store,
            "--work-tree",
            files,
            "commit",
            "-q",
            "-am",
            "mine",
        ],
    );
    let out = run();
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
}

#[test]
fn hook_with_unapproved_commands_blocks() {
    let org = Org::new();
    for mode in ["block", "warn", "async"] {
        org.release(
            org.fake.with(|d| d.sessions as u64),
            &format!("mode: {mode}\n{}", enforced(&check("secrets", 0))),
        );
        let c = org.repo("web");
        let out = c.push_hook();
        let said = text(&out);
        assert_eq!(out.status.code(), Some(2), "{mode}: {said}");
        assert!(said.contains("--exit 0"), "{said}");
        assert!(said.trim_end().ends_with("preci approve policy"), "{said}");
        assert!(!said.contains("internal error"), "{said}");
        assert_nothing_ran(&c);
    }
}

#[test]
fn a_background_run_with_unapproved_commands_says_so() {
    let org = Org::new();
    org.release(1, &enforced(&check("secrets", 0)));
    let c = org.repo("web");
    let out = c.preci().args(["run", "--detach"]).output().unwrap();
    let id = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let out = c.preci().args(["wait", &id]).output().unwrap();
    assert_eq!(out.status.code(), Some(2), "{}", text(&out));
    assert!(
        text(&out).contains("preci approve policy"),
        "{}",
        text(&out)
    );
}

#[test]
fn autodetected_checks_need_none() {
    let c = Clone::new("https://github.com/me/app", None);
    c.write(
        "package.json",
        r#"{"name":"x","version":"1.0.0","scripts":{"test":"node -e 0"}}"#,
    );
    c.commit_on_main();
    for script in ["node -e 1", "node -e 2"] {
        let out = c.run();
        assert_ne!(out.status.code(), Some(2), "{}", text(&out));
        assert!(!text(&out).contains("preci approve"), "{}", text(&out));
        c.write(
            "package.json",
            &format!(
                r#"{{"name":"x","version":"1.0.0","scripts":{{"test":"{script}","lint":"{script}"}}}}"#
            ),
        );
        c.commit_on_main();
    }
}

// ---- login, status, doctor ------------------------------------------------------------------

#[test]
fn login_shows_key_fingerprints() {
    let org = Org::new();
    org.release(4, &enforced(&check("secrets", 0)));
    let c = org.repo("web");
    // The server comes from .preci.yml. A test has no browser, so a code is shown.
    let out = c.preci().arg("login").output().unwrap();
    let said = text(&out);
    assert!(out.status.success(), "{said}");
    assert!(said.contains(&org.signer.public().fingerprint()), "{said}");
    let device = org.fake.with(|d| d.device_key.clone()).unwrap();
    let device = preci_attest::keys::PublicKey::parse(&device).unwrap();
    assert!(said.contains(&device.fingerprint()), "{said}");
    assert!(said.contains("WDJB-MJHT"), "{said}");
    assert!(said.contains("version 4"), "{said}");
}

#[test]
fn logout_ends_the_login() {
    let org = Org::new();
    org.release(1, &enforced(&check("secrets", 0)));
    let devices = trust_file().with_file_name("devices");
    let files = || std::fs::read_dir(&devices).unwrap().count();
    assert_ne!(files(), 0);
    let out = preci_command().arg("logout").output().unwrap();
    // The key goes, too: the server never enrolls a revoked one again.
    assert_eq!(files(), 0);
    assert!(text(&out).contains(&org.fake.url), "{}", text(&out));
    let before = org.fake.requests().len();
    let c = org.repo("web");
    let status = text(&c.preci().arg("status").output().unwrap());
    assert!(status.contains("preci login"), "{status}");
    assert_eq!(org.fake.requests().len(), before);
}

#[test]
fn doctor_checks_server_login_clock_and_policy() {
    let mut org = Org::new();
    org.release(5, &enforced(&check("secrets", 0)));
    let c = org.repo("web");
    c.approved();
    let findings = |c: &Clone| -> Vec<Value> {
        let out = c.preci().args(["doctor", "--json"]).output().unwrap();
        let all: Value = serde_json::from_slice(&out.stdout).unwrap();
        all["findings"].as_array().unwrap().clone()
    };
    let find = |all: &[Value], name: &str| all.iter().find(|f| f["check"] == name).cloned();

    let all = findings(&c);
    for name in ["org-server", "org-login", "org-policy"] {
        assert_eq!(find(&all, name).unwrap()["ok"], true, "{all:?}");
    }
    assert!(find(&all, "org-clock").is_none());

    org.fake.with(|d| d.clock_ahead = 7200);
    let clock = find(&findings(&c), "org-clock").unwrap();
    assert_eq!(clock["ok"], false);
    assert!(clock["message"].as_str().unwrap().contains("about 2 hours"));

    org.fake.stop();
    let all = findings(&c);
    assert_eq!(find(&all, "org-server").unwrap()["ok"], false, "{all:?}");
    assert_eq!(find(&all, "org-policy").unwrap()["ok"], true, "{all:?}");
}

#[test]
fn phase1_repo_without_org_never_calls_network() {
    // Logged in, and the feature branch names the server: still nothing.
    let org = Org::new();
    org.release(1, &enforced(&check("secrets", 0)));
    let c = Clone::new(
        "https://github.com/acme/web",
        Some(&format!("checks:\n{}", check("own", 0))),
    );
    let before = org.fake.requests().len();
    let report = c.report();
    assert_eq!(names(&report), ["own"]);
    assert_eq!(report["compliance"], "compliant");
    c.write(
        ".preci.yml",
        &format!("{}guard: warn\nchecks:\n{}", org.block(), check("own", 0)),
    );
    assert_eq!(names(&c.report()), ["own"]);
    for args in [&["status"][..], &["doctor"]] {
        c.preci().args(args).output().unwrap();
    }
    c.push_hook();
    assert_eq!(org.fake.requests().len(), before);
}

// ---- shared fingerprints --------------------------------------------------------------------

/// A failing check that says why, so that it has a failure to fingerprint.
fn noisy_check() -> String {
    check("test", 1).replace("\"--exit\"", "\"--stdout-lines\", \"1\", \"--exit\"")
}

/// An org repo on a branch with one failing check that the base never ran.
fn failing_branch(org: &Org) -> Clone {
    org.release(1, &enforced(&noisy_check()));
    let c = org.repo("web");
    c.approved();
    git(c.path(), &["checkout", "-q", "-b", "feature"]);
    c.write("README.md", "changed\n");
    git(c.path(), &["commit", "-q", "-a", "-m", "change"]);
    c
}

#[test]
fn shared_flaky_still_fails_the_run() {
    let org = Org::new();
    let c = failing_branch(&org);
    // The first run asks while the server can't answer, so no copy is saved.
    let path = "/api/v1/fingerprints".to_string();
    org.fake
        .with(|d| d.refuse = Some((path, 500, "internal".into())));
    let before = c.report();
    let failure = &before["checks"][0]["failures"][0];
    assert_eq!(failure["novelty"], "unknown", "{before}");
    let fingerprint = failure["fingerprint"].as_str().unwrap().to_string();

    org.fake.with(|d| {
        d.refuse = None;
        d.flaky = vec![fingerprint.clone()];
    });
    let out = c.preci().args(["run", "--json"]).output().unwrap();
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    let after: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        after["checks"][0]["failures"][0]["novelty"], "flaky",
        "{after}"
    );
    assert_eq!(after["checks"][0]["status"], "failed");
}

#[test]
fn only_hashes_of_an_org_repo_reach_the_server() {
    let org = Org::new();
    let c = failing_branch(&org);
    c.report();
    let head = git(c.path(), &["rev-parse", "HEAD"]);
    let reports = org.fake.with(|d| d.reports.clone());
    assert_eq!(reports.len(), 1, "{reports:?}");
    assert_eq!(reports[0]["repo"], "github.com/acme/web");
    let seen = reports[0]["seen"].as_array().unwrap();
    assert_eq!(seen.len(), 1, "{reports:?}");
    let mut keys: Vec<&String> = seen[0].as_object().unwrap().keys().collect();
    keys.sort();
    assert_eq!(keys, ["commit", "fingerprint", "passed"]);
    assert_eq!(seen[0]["commit"], head.trim());
    assert_eq!(seen[0]["passed"], false);
    assert_eq!(seen[0]["fingerprint"].as_str().unwrap().len(), 16);
    assert!(
        !reports[0].to_string().contains("stdout line"),
        "{reports:?}"
    );

    // Without an `org` block nothing is sent, whatever this computer is logged in to.
    org.fake.with(|d| d.requests.clear());
    let yml = format!("checks:\n{}", noisy_check());
    let plain = Clone::new("https://github.com/acme/plain.git", Some(&yml));
    assert_eq!(plain.run().status.code(), Some(1));
    assert!(org.fake.requests().is_empty(), "{:?}", org.fake.requests());
}

/// A clone without an `org` block whose default branch has got one that names `org`'s server.
fn behind_a_new_org(org: &Org) -> Clone {
    let clone = Clone::new("https://github.com/acme/app.git", Some(&checks_only()));
    clone.write(".preci.yml", &format!("{}{}", org.block(), checks_only()));
    clone.commit_on_main();
    git(clone.path(), &["reset", "-q", "--hard", "HEAD~1"]);
    clone
}

fn checks_only() -> String {
    format!("checks:\n{}", check("unit", 0))
}

#[test]
fn a_server_that_only_the_default_branch_names_hears_nothing() {
    let org = Org::new();
    org.release(1, "");
    let clone = behind_a_new_org(&org);
    org.fake.with(|d| d.requests.clear());
    for args in [&["run"][..], &["fix"], &["doctor"], &["status"]] {
        let out = clone.preci().args(args).output().unwrap();
        let requests = org.fake.with(|d| d.requests.clone());
        assert!(requests.is_empty(), "{args:?} {requests:?}: {}", text(&out));
    }
    let out = clone.run();
    assert!(
        text(&out).contains("preci approve policy"),
        "{}",
        text(&out)
    );
    let out = clone.approve();
    assert!(text(&out).contains(&org.fake.url), "{}", text(&out));
    clone.run();
    assert!(!org.fake.with(|d| d.requests.is_empty()));
}

#[test]
fn a_new_server_on_the_default_branch_does_not_replace_the_one_from_here() {
    let (old, new) = (Org::new(), Org::new());
    old.release(1, "");
    let clone = Clone::new(
        "https://github.com/acme/app.git",
        Some(&format!("{}{}", old.block(), checks_only())),
    );
    clone.write(".preci.yml", &format!("{}{}", new.block(), checks_only()));
    clone.commit_on_main();
    git(clone.path(), &["reset", "-q", "--hard", "HEAD~1"]);
    old.fake.with(|d| d.requests.clear());
    new.fake.with(|d| d.requests.clear());
    let out = clone.run();
    let said = text(&out);
    assert!(new.fake.with(|d| d.requests.is_empty()), "{said}");
    assert!(!old.fake.with(|d| d.requests.is_empty()), "{said}");
    assert!(
        said.contains(&new.fake.url) && said.contains(&old.fake.url),
        "{said}"
    );
}
