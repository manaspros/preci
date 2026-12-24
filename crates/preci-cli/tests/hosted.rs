//! `preci hosted`: which workflows GitHub runs, and turning the ones that only check off and on.
//! Only against the stub `gh`.

use std::fs;
use std::process::{Command, Output};

use base64::Engine as _;
use preci_testkit::{FixtureRepo, fixture};
use serde_json::{Value, json};

const CHECKS: &str = "name: CI\non: [push, pull_request]\njobs:\n  test:\n    runs-on: ubuntu-latest\n    steps:\n      - uses: actions/checkout@v4\n      - run: npm test\n";
const RELEASE: &str = "name: Release\non:\n  push:\n    tags: ['v*']\njobs:\n  out:\n    runs-on: ubuntu-latest\n    steps:\n      - run: npm publish\n";
const LIST: &str = "repos/acme/app/actions/workflows?per_page=100&page=1";
const RULES: &str = "repos/acme/app/rules/branches/main?per_page=100";

struct World {
    fx: FixtureRepo,
    gh: tempfile::TempDir,
    home: tempfile::TempDir,
}

impl World {
    /// A repo on GitHub with the workflows `CI` and `Release`, and the git hook.
    fn new() -> World {
        let w = World::without_hook();
        let out = w.preci(&["add", "git-hook"]);
        assert_eq!(out.status.code(), Some(0), "{}", all(&out));
        w
    }

    fn without_hook() -> World {
        let fx = fixture("empty");
        let ok = Command::new("git")
            .args(["remote", "add", "origin", "https://github.com/acme/app.git"])
            .current_dir(fx.dir.path())
            .status();
        assert!(ok.unwrap().success());
        let w = World {
            fx,
            gh: tempfile::tempdir().unwrap(),
            home: tempfile::tempdir().unwrap(),
        };
        w.answer(
            "repos/acme/app",
            json!({"default_branch": "main", "permissions": {"push": true}}),
        );
        w.answer("repos/acme/app/branches/main", json!({"protected": false}));
        w.answer(RULES, json!([]));
        w.workflows(&[
            ("CI", "ci.yml", CHECKS),
            ("Release", "release.yml", RELEASE),
        ]);
        w
    }

    /// GitHub has these, on its default branch and here. Their ids are 1, 2, and so on.
    fn workflows(&self, files: &[(&str, &str, &str)]) {
        let mut list = Vec::new();
        for (i, (name, file, text)) in files.iter().enumerate() {
            let path = format!(".github/workflows/{file}");
            self.fx.write(&path, text);
            self.on_github(file, text);
            list.push(json!({"id": i + 1, "name": name, "path": path, "state": "active"}));
        }
        self.answer(LIST, json!({"total_count": list.len(), "workflows": list}));
    }

    fn on_github(&self, file: &str, text: &str) {
        let content = base64::engine::general_purpose::STANDARD.encode(text);
        self.answer(
            &format!("repos/acme/app/contents/.github/workflows/{file}?ref=main"),
            json!({"encoding": "base64", "content": content}),
        );
    }

    fn put(&self, name: &str, text: &str) {
        fs::write(self.gh.path().join(name), text).unwrap();
    }

    fn answer(&self, path: &str, body: Value) {
        self.put(&name_of(path), &body.to_string());
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut cmd = preci_testkit::preci_command();
        cmd.args(args)
            .current_dir(self.fx.dir.path())
            .env("STUB_GH_DIR", self.gh.path())
            .env("PRECI_TEST_GH", preci_stubs::gh_path());
        // The one who runs the tests may be an agent.
        for var in [
            "CLAUDECODE",
            "CODEX_SANDBOX",
            "CURSOR_AGENT",
            "COPILOT_AGENT",
            "AI_AGENT",
        ] {
            cmd.env_remove(var);
        }
        for var in [
            "HOME",
            "USERPROFILE",
            "APPDATA",
            "LOCALAPPDATA",
            "XDG_CONFIG_HOME",
        ] {
            cmd.env(var, self.home.path());
        }
        cmd
    }

    fn preci(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    /// With a person who answers the question with `says`.
    fn person(&self, args: &[&str], says: &str) -> Output {
        let mut cmd = self.command(args);
        cmd.env("PRECI_TEST_SAYS", says).output().unwrap()
    }

    /// The workflows that `gh` was told to change.
    fn switched(&self) -> Vec<String> {
        fs::read_to_string(self.gh.path().join("calls.log"))
            .unwrap_or_default()
            .lines()
            .filter(|l| l.starts_with("workflow "))
            .map(String::from)
            .collect()
    }
}

fn name_of(path: &str) -> String {
    path.chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect()
}

fn all(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

#[test]
fn off_names_each_workflow_and_everyone_and_on_takes_back_only_that() {
    let w = World::new();
    let out = w.person(&["hosted", "off"], "yes");
    let text = all(&out);
    assert_eq!(out.status.code(), Some(0), "{text}");
    for said in [
        "CI (ci.yml)",
        "Release (release.yml): it runs for tags",
        "everyone",
        "forks",
        "preci hosted on",
    ] {
        assert!(text.contains(said), "{said}: {text}");
    }
    assert_eq!(w.switched(), ["workflow disable 1 -R acme/app"]);

    let status = all(&w.preci(&["status"]));
    assert!(status.contains("off on GitHub: CI"), "{status}");
    let json: Value = serde_json::from_slice(&w.preci(&["status", "--json"]).stdout).unwrap();
    assert_eq!(json["hosted_off"], json!(["CI"]));
    let doctor = all(&w.preci(&["doctor"]));
    assert!(doctor.contains("off on GitHub: CI"), "{doctor}");
    let shown = all(&w.preci(&["hosted"]));
    assert!(shown.contains("turned off by preci"), "{shown}");

    let out = w.preci(&["hosted", "on"]);
    assert_eq!(out.status.code(), Some(0), "{}", all(&out));
    assert_eq!(w.switched()[1..], ["workflow enable 1 -R acme/app"]);
    assert!(!all(&w.preci(&["status"])).contains("off on GitHub"));
    let out = w.preci(&["hosted", "on"]);
    assert_eq!(out.status.code(), Some(0), "{}", all(&out));
    assert_eq!(w.switched().len(), 2, "nothing left to turn on");
}

#[test]
fn a_workflow_that_someone_else_turned_off_is_left_and_named() {
    let w = World::new();
    w.person(&["hosted", "off"], "yes");
    let list = fs::read_to_string(w.gh.path().join(name_of(LIST))).unwrap();
    w.put(
        &name_of(LIST),
        &list.replace("\"active\"", "\"disabled_manually\""),
    );
    let out = all(&w.preci(&["hosted", "on"]));
    assert_eq!(
        w.switched()[1..],
        ["workflow enable 1 -R acme/app"],
        "{out}"
    );
    let shown = all(&w.preci(&["hosted"]));
    assert!(shown.contains("gh workflow enable 2"), "{shown}");
}

#[test]
fn only_the_yes_of_a_person_turns_anything_off() {
    let w = World::new();
    let no = w.person(&["hosted", "off"], "no");
    assert_eq!(no.status.code(), Some(0), "{}", all(&no));
    // Nobody to ask.
    let out = w.preci(&["hosted", "off"]);
    assert_eq!(out.status.code(), Some(1), "{}", all(&out));
    assert!(all(&out).contains("preci hosted off"), "{}", all(&out));
    // An agent, even if it pretends that somebody answered.
    for args in [["hosted", "off"], ["hosted", "on"]] {
        let mut cmd = w.command(&args);
        cmd.env("PRECI_TEST_SAYS", "yes").env("CLAUDECODE", "1");
        let out = cmd.output().unwrap();
        assert_eq!(out.status.code(), Some(1), "{}", all(&out));
        assert!(all(&out).contains("person"), "{}", all(&out));
    }
    assert!(w.switched().is_empty());
}

#[test]
fn a_workflow_with_a_required_check_stays_on() {
    let rule = json!([{"type": "required_status_checks", "parameters":
        {"required_status_checks": [{"context": "test"}]}}]);
    let old = json!({"protected": true, "protection":
        {"required_status_checks": {"contexts": ["test"], "checks": []}}});
    for (path, body) in [(RULES, rule), ("repos/acme/app/branches/main", old)] {
        let w = World::new();
        w.answer(path, body);
        let text = all(&w.person(&["hosted", "off"], "yes"));
        assert!(w.switched().is_empty(), "{text}");
        assert!(text.contains("`test`") && text.contains("merge"), "{text}");
    }
}

#[test]
fn without_an_answer_about_the_required_checks_nothing_is_turned_off() {
    let w = World::new();
    w.put(
        &format!("{}.err", name_of(RULES)),
        "gh: Server Error (HTTP 500)",
    );
    let out = w.person(&["hosted", "off"], "yes");
    assert_eq!(out.status.code(), Some(1), "{}", all(&out));
    assert!(w.switched().is_empty());
    // A plan without rules can't have any.
    w.put(
        &format!("{}.err", name_of(RULES)),
        "gh: Upgrade to GitHub Pro or make this repository public to enable this feature. (HTTP 403)",
    );
    let out = w.person(&["hosted", "off"], "yes");
    assert_eq!(out.status.code(), Some(0), "{}", all(&out));
    assert_eq!(w.switched().len(), 1);
}

#[test]
fn what_github_has_counts_as_much_as_the_file_here() {
    let w = World::new();
    w.on_github("ci.yml", &CHECKS.replace("npm test", "npm publish"));
    let text = all(&w.person(&["hosted", "off"], "yes"));
    assert!(w.switched().is_empty(), "{text}");
    let w = World::new();
    w.fx.write(
        ".github/workflows/ci.yml",
        &CHECKS.replace("npm test", "npm publish"),
    );
    let text = all(&w.person(&["hosted", "off"], "yes"));
    assert!(w.switched().is_empty(), "{text}");
}

#[test]
fn a_workflow_that_another_one_waits_for_stays_on() {
    let w = World::new();
    let after = "name: Preview\non:\n  workflow_run:\n    workflows: [CI]\njobs: {}\n";
    w.workflows(&[("CI", "ci.yml", CHECKS), ("Preview", "preview.yml", after)]);
    let text = all(&w.person(&["hosted", "off"], "yes"));
    assert!(w.switched().is_empty(), "{text}");
    assert!(text.contains("`Preview` starts after it"), "{text}");
}

#[test]
fn a_check_that_only_runs_on_github_is_named_before_the_question() {
    let w = World::new();
    w.fx.write(
        ".preci.yml",
        "version: 1\nchecks:\n  docs:\n    run: [\"make\", \"docs\"]\n    where: remote\n",
    );
    let text = all(&w.person(&["hosted", "off"], "no"));
    assert!(text.contains("docs") && text.contains("nowhere"), "{text}");
}

#[test]
fn nothing_is_turned_off_when_pushes_would_not_be_checked_or_the_login_may_not() {
    let w = World::without_hook();
    let out = w.person(&["hosted", "off"], "yes");
    assert_eq!(out.status.code(), Some(1), "{}", all(&out));
    assert!(all(&out).contains("preci add git-hook"), "{}", all(&out));
    let w = World::new();
    w.answer(
        "repos/acme/app",
        json!({"default_branch": "main", "permissions": {"push": false}}),
    );
    let out = w.person(&["hosted", "off"], "yes");
    assert_eq!(out.status.code(), Some(1), "{}", all(&out));
    assert!(all(&out).contains("write access"), "{}", all(&out));
    w.put("logged-out", "");
    let out = w.person(&["hosted", "off"], "yes");
    assert!(all(&out).contains("gh auth login"), "{}", all(&out));
    assert!(w.switched().is_empty());
}

#[test]
fn a_refused_change_is_an_error_and_is_not_remembered() {
    let w = World::new();
    w.put(
        "workflow_disable_1.err",
        "HTTP 403: Resource not accessible",
    );
    let out = w.person(&["hosted", "off"], "yes");
    assert_eq!(out.status.code(), Some(1), "{}", all(&out));
    assert!(all(&out).contains("CI"), "{}", all(&out));
    assert!(!all(&w.preci(&["status"])).contains("off on GitHub"));
}

#[test]
fn to_remove_the_git_hook_while_workflows_are_off_is_said_out_loud() {
    let w = World::new();
    w.person(&["hosted", "off"], "yes");
    let out = all(&w.preci(&["remove", "git-hook"]));
    assert!(out.contains("preci hosted on"), "{out}");
    let doctor = w.preci(&["doctor"]);
    let text = all(&doctor);
    assert_eq!(doctor.status.code(), Some(1), "{text}");
    assert!(text.contains("nothing checks"), "{text}");
}
