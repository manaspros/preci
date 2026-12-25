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

const PROTECTED: &str = "repos/acme/app/branches?protected=true&per_page=100";
const RULESETS: &str = "repos/acme/app/rulesets?includes_parents=true&per_page=100";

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
        let ok = preci_testkit::sandboxed("git")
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
        w.answer(PROTECTED, json!([]));
        w.answer(RULESETS, json!([]));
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
        "Colleagues and forks without preci then have no check at all",
        "preci hosted on",
    ] {
        assert!(text.contains(said), "{said}: {text}");
    }
    assert_eq!(w.switched(), ["workflow disable 1 -R acme/app"]);

    let status = all(&w.preci(&["status"]));
    assert!(status.contains("off on GitHub: CI"), "{status}");
    assert!(status.contains("CI runs only on this laptop"), "{status}");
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

/// The plan shows what a job asks for next to what this computer has.
#[test]
fn the_plan_shows_the_versions_of_both_sides() {
    let w = world_to_skip();
    let text = CHECKS.replace("ubuntu-latest", runner()).replace(
        "      - run: npm test\n",
        "      - uses: dtolnay/rust-toolchain@1.2.3\n      - uses: hashicorp/setup-terraform@v3\n        with: {terraform_version: 0.0.1}\n      - run: npm test\n",
    );
    w.workflows(&[("CI", "ci.yml", &text)]);
    let said = all(&w.person(&["hosted"], "no"));
    let line = said.lines().find(|l| l.contains("ci.yml/test")).unwrap();
    assert!(line.contains("skipped") && line.contains("1.2.3"), "{said}");
    // The one that builds this test is here.
    let rustc = Command::new("rustc").arg("--version").output().unwrap();
    let rustc = String::from_utf8_lossy(&rustc.stdout).into_owned();
    let version = rustc.split(' ').nth(1).unwrap();
    assert!(
        line.contains(&format!("here {version}")),
        "{version}: {said}"
    );
}

/// A mark of this commit can be there from before, so the text doesn't promise too much.
#[test]
fn the_plan_promises_nothing_about_a_push_without_preci() {
    let w = world_to_skip();
    let said = all(&w.person(&["hosted"], "no"));
    assert!(
        !said.contains("pushes without preci run everything"),
        "{said}"
    );
    assert!(said.contains("--no-verify"), "{said}");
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

/// `CHECKS` for the system that runs the test, with a check here that does the same.
fn world_to_skip() -> World {
    let w = World::new();
    let runner = match std::env::consts::OS {
        "windows" => "windows-latest",
        "macos" => "macos-latest",
        _ => "ubuntu-latest",
    };
    let checks = CHECKS.replace("ubuntu-latest", runner) + "\n  # a comment that stays\n";
    w.workflows(&[
        ("CI", "ci.yml", &checks),
        ("Release", "release.yml", RELEASE),
    ]);
    w.fx.write(
        ".preci.yml",
        "version: 1\nchecks:\n  unit:\n    run: [npm, test]\n",
    );
    w
}

fn file(w: &World, name: &str) -> String {
    fs::read_to_string(w.fx.dir.path().join(name)).unwrap()
}

#[test]
fn the_plan_shows_the_change_writes_it_after_a_yes_and_takes_it_back() {
    let w = world_to_skip();
    let before = file(&w, ".github/workflows/ci.yml");
    let no = all(&w.person(&["hosted"], "no"));
    assert!(
        no.contains("skipped  ci.yml/test (checked here by unit)"),
        "{no}"
    );
    assert!(
        no.contains("+     if: ${{") && no.contains("Nothing changed"),
        "{no}"
    );
    assert_eq!(file(&w, ".github/workflows/ci.yml"), before);

    let out = w.person(&["hosted"], "yes,no");
    assert_eq!(out.status.code(), Some(0), "{}", all(&out));
    assert!(all(&out).contains("preci propose"), "{}", all(&out));
    let after = file(&w, ".github/workflows/ci.yml");
    assert!(
        after.contains("PRECI_PASSED_") && after.contains("# a comment that stays"),
        "{after}"
    );
    assert_eq!(file(&w, ".github/workflows/release.yml"), RELEASE);
    let again = all(&w.person(&["hosted"], "yes,no"));
    assert!(again.contains("No file has to change"), "{again}");

    let out = w.person(&["hosted", "--undo"], "yes");
    assert_eq!(out.status.code(), Some(0), "{}", all(&out));
    assert_eq!(file(&w, ".github/workflows/ci.yml"), before);
    assert!(w.switched().is_empty());
}

#[test]
fn a_job_on_another_system_needs_a_yes_of_its_own() {
    let w = world_to_skip();
    let other = match std::env::consts::OS {
        "linux" => "windows-latest",
        _ => "ubuntu-latest",
    };
    w.workflows(&[(
        "CI",
        "ci.yml",
        &CHECKS
            .replace("ubuntu-latest", other)
            .replace("npm test", "npm test\n        shell: bash"),
    )]);
    let no = all(&w.person(&["hosted"], "no"));
    assert!(no.contains("Count a pass on this computer"), "{no}");
    assert!(!file(&w, ".preci.yml").contains("replaces"), "{no}");
    let out = w.person(&["hosted"], "yes,yes,no");
    assert_eq!(out.status.code(), Some(0), "{}", all(&out));
    assert!(
        file(&w, ".preci.yml").contains("replaces: [\"ci.yml/test: npm test #"),
        "{}",
        all(&out)
    );
    assert!(file(&w, ".github/workflows/ci.yml").contains("PRECI_PASSED_"));
    w.person(&["hosted", "--undo"], "yes");
    assert!(!file(&w, ".preci.yml").contains("replaces"));
}

#[test]
fn an_agent_gets_json_and_writes_only_on_a_branch() {
    let w = world_to_skip();
    git(&w, &["add", "-A"]);
    git(&w, &["commit", "-q", "-m", "files"]);
    git(&w, &["branch", "-M", "main"]);
    let agent = |args: &[&str]| w.command(args).env("CLAUDECODE", "1").output().unwrap();
    let out = agent(&["hosted", "--agent"]);
    let json: Value =
        serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: {}", all(&out)));
    assert_eq!(
        json["jobs"][0]["result"], "skipped_after_a_pass_here",
        "{json}"
    );
    assert_eq!(json["written"], false);
    assert!(
        json["diff"].as_str().unwrap().contains("PRECI_PASSED_"),
        "{json}"
    );
    let out = agent(&["hosted", "--agent", "--yes"]);
    assert_eq!(out.status.code(), Some(1), "{}", all(&out));
    assert!(all(&out).contains("git switch -c"), "{}", all(&out));
    assert!(!file(&w, ".github/workflows/ci.yml").contains("PRECI_PASSED_"));
    git(&w, &["checkout", "-q", "-b", "skip"]);
    let out = agent(&["hosted", "--agent", "--yes"]);
    assert_eq!(out.status.code(), Some(0), "{}", all(&out));
    assert!(file(&w, ".github/workflows/ci.yml").contains("PRECI_PASSED_"));
}

#[test]
fn when_nothing_can_be_skipped_it_says_so() {
    let w = world_to_skip();
    w.workflows(&[("Release", "release.yml", RELEASE)]);
    fs::remove_file(w.fx.dir.path().join(".github/workflows/ci.yml")).unwrap();
    let text = all(&w.person(&["hosted"], "yes"));
    assert!(text.contains("can't skip any of these jobs"), "{text}");
    assert!(text.contains("No file has to change"), "{text}");
}

fn git(w: &World, args: &[&str]) {
    let out = preci_testkit::sandboxed("git")
        .args(args)
        .current_dir(w.fx.dir.path())
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {}", all(&out));
}

#[test]
fn the_setup_asks_where_ci_should_run() {
    let setup = |w: &World, answer: &str, says: &str| {
        let mut cmd = w.command(&["setup"]);
        cmd.env("PRECI_TEST_SETUP_SELECTION", "git-hook")
            .env("PRECI_TEST_WHERE", answer)
            .env("PRECI_TEST_SAYS", says);
        let out = cmd.output().unwrap();
        assert_eq!(out.status.code(), Some(0), "{}", all(&out));
        all(&out)
    };
    let prepared = |w: &World| file(w, ".github/workflows/ci.yml").contains("PRECI_PASSED_");

    let w = world_to_skip();
    let said = setup(&w, "1", "yes");
    assert!(said.contains("as before"), "{said}");
    assert!(!prepared(&w) && w.switched().is_empty());

    let said = setup(&w, "2", "no");
    assert!(
        said.contains("everyone") && w.switched().is_empty(),
        "{said}"
    );
    // Enter takes the first answer, and that changes nothing without a yes either.
    let said = setup(&w, "", "no");
    assert!(
        said.contains("On this laptop. GitHub runs only what didn't pass here (recommended)"),
        "{said}"
    );
    assert!(
        said.contains("+     if: ${{") && said.contains("Nothing changed"),
        "{said}"
    );
    assert!(!prepared(&w) && w.switched().is_empty(), "{said}");
    let said = setup(&w, "0", "yes,no");
    assert!(prepared(&w) && w.switched().is_empty(), "{said}");

    let w = world_to_skip();
    setup(&w, "2", "yes");
    assert_eq!(w.switched(), ["workflow disable 1 -R acme/app"]);

    // Without a login the setup is still done, and the next command is there.
    let w = world_to_skip();
    w.put("logged-out", "");
    let said = setup(&w, "2", "yes");
    assert!(said.contains("gh auth login"), "{said}");
}

#[test]
fn an_agent_is_told_that_a_person_decides_where_ci_runs() {
    let w = world_to_skip();
    let out = w.preci(&["setup", "--agent"]);
    let json: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(
        json["person_must"].to_string().contains("preci hosted off"),
        "{json}"
    );
    assert!(w.switched().is_empty());
}

const CI: &str = ".github/workflows/ci.yml";

/// The text of `ci.yml` after `preci hosted` wrote its change.
fn written(w: &World) -> String {
    let out = w.person(&["hosted"], "yes,no");
    assert_eq!(out.status.code(), Some(0), "{}", all(&out));
    let text = file(w, CI);
    assert!(text.contains("PRECI_PASSED_"), "{}", all(&out));
    text
}

fn runner() -> &'static str {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("windows", "aarch64") => "windows-11-arm",
        ("windows", _) => "windows-latest",
        ("macos", "x86_64") => "macos-15-intel",
        ("macos", _) => "macos-latest",
        (_, "aarch64") => "ubuntu-24.04-arm",
        _ => "ubuntu-latest",
    }
}

/// What somebody changed is never lost, and the file stays one that GitHub can read.
#[test]
fn undo_refuses_what_somebody_changed_and_names_the_line() {
    // A matrix, of which preci splits one leg off, and a job after it.
    let other = if runner() == "ubuntu-latest" {
        "macos-latest"
    } else {
        "ubuntu-latest"
    };
    let matrix = format!(
        "name: CI\non: [push, pull_request]\njobs:\n  test:\n    strategy:\n      matrix:\n        os: [{}, {other}]\n    runs-on: ${{{{ matrix.os }}}}\n    steps:\n      - run: npm test\n  mine:\n    if: github.actor != 'x'\n    runs-on: {}\n    steps:\n      - run: npm test\n",
        runner(),
        runner()
    );
    let w = world_to_skip();
    w.workflows(&[("CI", "ci.yml", &matrix)]);
    let good = written(&w);
    let end = "  # end of a job added by preci hosted\n";
    assert!(good.contains(end), "{good}");
    let marked = good
        .lines()
        .find(|l| l.starts_with("    if: ${{ (github.actor"))
        .unwrap()
        .to_string();
    let cases = [
        ("the end comment is gone", good.replace(end, "")),
        (
            "a condition was edited",
            good.replacen("(github.actor != 'x')", "(github.actor != 'y')", 1),
        ),
        (
            "the split job was edited",
            good.replacen(
                "    steps:\n      - run: npm test\n",
                "    steps:\n      - run: npm test\n      - run: npm run mine\n",
                1,
            ),
        ),
        (
            "a comment on the line",
            good.replace(
                &marked,
                &format!(
                    "{} && true # added by preci hosted",
                    marked.split(" }} #").next().unwrap()
                ),
            ),
        ),
    ];
    for (what, edited) in cases {
        assert_ne!(edited, good, "{what}");
        w.fx.write(CI, &edited);
        let out = w.person(&["hosted", "--undo"], "yes");
        assert_eq!(out.status.code(), Some(1), "{what}: {}", all(&out));
        assert!(
            all(&out).contains("ci.yml") && all(&out).contains("line "),
            "{what}: {}",
            all(&out)
        );
        assert_eq!(file(&w, CI), edited, "{what}");
    }
    // Only the mark at the end of the line is gone. It is still the line that preci wrote.
    w.fx.write(
        CI,
        &good.replace(&marked, marked.trim_end_matches(" # added by preci hosted")),
    );
    let out = w.person(&["hosted", "--undo"], "yes");
    assert_eq!(out.status.code(), Some(0), "{}", all(&out));
    assert_eq!(file(&w, CI), matrix);
}

#[test]
fn undo_gives_back_each_byte() {
    let text = CHECKS.replace("ubuntu-latest", runner());
    let own = text.replace("  test:\n", "  test:\n    if: github.actor != 'x'\n");
    for before in [
        // Both kinds of line ends in one file.
        own.replace(
            "    if: github.actor != 'x'\n",
            "    if: github.actor != 'x'\r\n",
        ),
        own.replacen('\n', "\r\n", 2),
        text.replacen('\n', "\r\n", 3),
        text.trim_end().to_string(),
        // The line that is replaced is the last one, and nothing ends it.
        text.replace("  test:\n", "  test:\n    name: test\n")
            .trim_end()
            .to_string()
            + "\n    if: github.actor != 'x'",
    ] {
        let w = world_to_skip();
        w.workflows(&[("CI", "ci.yml", &before)]);
        written(&w);
        let out = w.person(&["hosted", "--undo"], "yes");
        assert_eq!(out.status.code(), Some(0), "{}", all(&out));
        assert_eq!(file(&w, CI), before);
    }
}

/// `preci hosted` is the command that repairs a copied or an added job.
#[test]
fn the_plan_repairs_a_copied_and_an_added_job() {
    let w = world_to_skip();
    let good = written(&w);
    let from = good.find("  test:\n").unwrap();
    let to = good.find("\n  # a comment that stays").unwrap();
    let copy = good[from..to]
        .replace("  test:\n", "  other:\n")
        .replace("npm test", "npm run other");
    let after = format!(
        "  e2e:\n    needs: test\n    runs-on: {}\n    steps:\n      - run: make e2e\n",
        runner()
    );
    w.fx.write(CI, &format!("{}\n{copy}{after}", good[..to].trim_end()));
    let text = written(&w);
    assert_eq!(text.matches("ci.yml/test;").count(), 1, "{text}");
    assert!(
        text.contains("  e2e:\n    if: ${{ !failure() && !cancelled() }}"),
        "{text}"
    );
}

/// One job that can't be edited doesn't take the others with it.
#[test]
fn a_job_that_cannot_be_edited_leaves_the_others_alone() {
    let w = world_to_skip();
    let more = format!(
        "{}  lint:\n    if: >-\n      github.actor != 'x' &&\n      github.actor != 'y'\n    runs-on: {}\n    steps:\n      - run: npm run lint\n",
        CHECKS.replace("ubuntu-latest", runner()),
        runner()
    );
    w.workflows(&[("CI", "ci.yml", &more)]);
    w.fx.write(
        ".preci.yml",
        "version: 1\nchecks:\n  unit:\n    run: [npm, test]\n  lint:\n    run: [npm, run, lint]\n",
    );
    let out = w.person(&["hosted"], "yes,no");
    let said = all(&out);
    let text = file(&w, CI);
    assert!(text.contains(":ci.yml/test;"), "{said}");
    assert!(!text.contains(":ci.yml/lint;"), "{text}");
    assert!(said.contains("runs     ci.yml/lint"), "{said}");
    // The job has an `if:` already, and two of them are no valid file.
    assert!(said.contains("Replace the `if:`"), "{said}");
}

#[test]
fn a_second_claim_is_added_to_the_first() {
    let other = if runner() == "ubuntu-latest" {
        "macos-latest"
    } else {
        "ubuntu-latest"
    };
    let one = CHECKS.replace("ubuntu-latest", other);
    for first in [
        "    replaces: [\"ci.yml/x: make x\"]\n",
        "    replaces:\n      - \"ci.yml/x: make x\"\n",
    ] {
        let w = world_to_skip();
        w.workflows(&[("CI", "ci.yml", &one)]);
        let checks = format!("version: 1\nchecks:\n  unit:\n    run: [npm, test]\n{first}");
        w.fx.write(".preci.yml", &checks);
        let out = w.person(&["hosted"], "yes,yes,no");
        assert_eq!(out.status.code(), Some(0), "{}", all(&out));
        let text = file(&w, ".preci.yml");
        assert!(
            text.contains("make x") && text.contains("ci.yml/test: npm test #"),
            "{text}"
        );
        // And one more, for a job that is new.
        let more = file(&w, CI)
            + &format!("  again:\n    runs-on: {other}\n    steps:\n      - run: npm test\n");
        w.fx.write(CI, &more);
        let out = w.person(&["hosted"], "yes,yes,no");
        assert_eq!(out.status.code(), Some(0), "{}", all(&out));
        let text = file(&w, ".preci.yml");
        assert!(
            text.contains("ci.yml/again: npm test #") && text.contains("ci.yml/test: npm test #"),
            "{text}"
        );
        preci_core::config::parse_config(&text).unwrap();
        w.fx.write(CI, &one);
        w.person(&["hosted", "--undo"], "yes");
        assert_eq!(file(&w, ".preci.yml"), checks);
    }
}

/// After a person said that a check stands in for a step, and the step changed.
#[test]
fn a_changed_step_is_asked_about_again() {
    let other = if runner() == "ubuntu-latest" {
        "macos-latest"
    } else {
        "ubuntu-latest"
    };
    let one = CHECKS.replace("ubuntu-latest", other);
    let w = world_to_skip();
    w.workflows(&[("CI", "ci.yml", &one)]);
    w.person(&["hosted"], "yes,yes,no");
    let first = file(&w, ".preci.yml");
    w.fx.write(
        CI,
        &file(&w, CI).replace(
            "- run: npm test",
            "- run: npm test\n        env: {SUITE: all}",
        ),
    );
    let no = all(&w.person(&["hosted"], "no"));
    assert!(no.contains("changed"), "{no}");
    w.person(&["hosted"], "yes,yes,no");
    let second = file(&w, ".preci.yml");
    assert_ne!(first, second);
    assert_eq!(second.matches("ci.yml/test").count(), 1, "{second}");
}

/// The choice about pull requests: asked once, `run` is what happens without an answer.
#[test]
fn the_plan_asks_about_pull_requests() {
    let ask = |w: &World, answer: &str, says: &str| {
        let mut cmd = w.command(&["hosted"]);
        cmd.env("PRECI_TEST_SAYS", says)
            .env("PRECI_TEST_PULLS", answer);
        all(&cmd.output().unwrap())
    };
    let w = world_to_skip();
    let said = ask(&w, "run", "yes,no");
    assert!(
        said.contains("https://github.com/acme/app/settings/rules"),
        "{said}"
    );
    assert!(said.contains("up to date"), "{said}");
    assert!(
        !file(&w, ".preci.yml").contains("hosted_pull_requests"),
        "{said}"
    );
    // The run for the push is the only one that GitHub can skip then.
    assert!(!file(&w, CI).contains("branches: ["), "{}", file(&w, CI));

    let checks = "version: 1\nchecks:\n  unit:\n    run: [npm, test]\n";
    let w = world_to_skip();
    let said = ask(&w, "skip", "yes,no");
    let text = file(&w, ".preci.yml");
    assert!(
        text.contains("\nhosted_pull_requests: skip"),
        "{text} {said}"
    );
    preci_core::config::parse_config(&text).unwrap();
    let said = ask(&w, "skip", "yes,no");
    assert!(!said.contains("settings/rules"), "asked once: {said}");
    w.person(&["hosted", "--undo"], "yes");
    assert_eq!(file(&w, ".preci.yml"), checks);

    // With the rule there is nothing to ask.
    let w = world_to_skip();
    w.answer(
        RULES,
        json!([{"type": "required_status_checks", "parameters": {
        "strict_required_status_checks_policy": true,
        "required_status_checks": [{"context": "x"}]}}]),
    );
    let said = ask(&w, "skip", "yes,no");
    assert!(
        !file(&w, ".preci.yml").contains("hosted_pull_requests"),
        "{said}"
    );
    assert!(file(&w, CI).contains("PRECI_PASSED_"));
}

#[test]
fn a_workflow_for_pull_requests_only_saves_nothing_without_the_choice() {
    let text = CHECKS.replace("ubuntu-latest", runner()).replace(
        "on: [push, pull_request]",
        "on:\n  push:\n    branches: [main]\n  pull_request:",
    );
    let w = world_to_skip();
    w.workflows(&[("CI", "ci.yml", &text)]);
    let said = all(&w.person(&["hosted"], "yes,no"));
    assert!(said.contains("saves nothing"), "{said}");
    assert!(!file(&w, CI).contains("PRECI_PASSED_"), "{said}");
    let mut cmd = w.command(&["hosted"]);
    cmd.env("PRECI_TEST_SAYS", "yes,no")
        .env("PRECI_TEST_PULLS", "skip");
    let said = all(&cmd.output().unwrap());
    assert!(file(&w, CI).contains("PRECI_PASSED_"), "{said}");
}

#[test]
fn off_names_each_step_that_no_check_here_does() {
    let w = World::new();
    w.fx.write(
        ".preci.yml",
        "version: 1\nchecks:\n  lint:\n    run: [npm, run, lint]\n",
    );
    let said = all(&w.person(&["hosted", "off"], "no"));
    assert!(
        said.contains("ci.yml/test: npm test") && said.contains("nowhere"),
        "{said}"
    );
    w.fx.write(
        ".preci.yml",
        "version: 1\nchecks:\n  unit:\n    run: [npm, test]\n",
    );
    let said = all(&w.person(&["hosted", "off"], "no"));
    assert!(!said.contains("nowhere"), "{said}");
    // Without the checks of this repo nobody can say what is missing.
    w.fx.write(".preci.yml", "version: 1\nchecks: 7\n");
    let out = w.person(&["hosted", "off"], "yes");
    assert_eq!(out.status.code(), Some(1), "{}", all(&out));
    assert!(w.switched().is_empty(), "{}", all(&out));
}

#[test]
fn a_repo_with_a_new_name_keeps_its_list() {
    let w = World::new();
    w.person(&["hosted", "off"], "yes");
    // The same repo, under the name that it has now.
    git(
        &w,
        &[
            "remote",
            "set-url",
            "origin",
            "https://github.com/acme/new.git",
        ],
    );
    let list = fs::read_to_string(w.gh.path().join(name_of(LIST))).unwrap();
    for (path, body) in [
        (LIST, serde_json::from_str(&list).unwrap()),
        (
            "repos/acme/app",
            json!({"default_branch": "main", "permissions": {"push": true}}),
        ),
    ] {
        w.answer(&path.replace("acme/app", "acme/new"), body);
    }
    let shown = all(&w.preci(&["hosted"]));
    assert!(shown.contains("turned off by preci"), "{shown}");
    let out = w.preci(&["hosted", "on"]);
    assert_eq!(out.status.code(), Some(0), "{}", all(&out));
    assert_eq!(
        w.switched()[1..],
        ["workflow enable 1 -R acme/new"],
        "{}",
        all(&out)
    );

    // Really another repo: the list is about the first one, and says how to turn that on.
    let w = World::new();
    w.person(&["hosted", "off"], "yes");
    git(
        &w,
        &[
            "remote",
            "set-url",
            "origin",
            "https://github.com/acme/new.git",
        ],
    );
    let other = json!({"total_count": 1, "workflows": [{"id": 77, "name": "X", "path": "x.yml", "state": "active"}]});
    w.answer(&LIST.replace("acme/app", "acme/new"), other);
    let said = all(&w.preci(&["hosted", "on"]));
    assert!(said.contains("gh workflow enable 1 -R acme/app"), "{said}");
}

#[test]
fn a_check_that_any_branch_requires_keeps_its_workflow_on() {
    let required = json!({"type": "required_status_checks", "parameters":
        {"required_status_checks": [{"context": "test"}]}});
    let w = World::new();
    w.answer(
        PROTECTED,
        json!([{"name": "release/1", "protected": true, "protection":
        {"required_status_checks": {"contexts": ["test"], "checks": []}}}]),
    );
    let said = all(&w.person(&["hosted", "off"], "yes"));
    assert!(
        w.switched().is_empty() && said.contains("release/1"),
        "{said}"
    );

    // A rule for a branch that isn't there yet, and one that names the workflow itself.
    let workflow = json!({"type": "workflows", "parameters":
        {"workflows": [{"path": ".github/workflows/ci.yml", "repository_id": 1}]}});
    for rule in [required, workflow] {
        let w = World::new();
        w.answer(
            RULESETS,
            json!([{"id": 5, "name": "releases", "target": "branch", "enforcement": "active"}]),
        );
        w.answer(
            "repos/acme/app/rulesets/5?includes_parents=true",
            json!({"id": 5, "rules": [rule]}),
        );
        let said = all(&w.person(&["hosted", "off"], "yes"));
        assert!(
            w.switched().is_empty() && said.contains("releases"),
            "{said}"
        );
    }
}

/// GitHub also drops a run that still waits when a newer one joins its group, whatever
/// `cancel-in-progress` says. So on the default branch each run has a group of its own.
#[test]
fn no_run_on_the_default_branch_is_ever_dropped() {
    let text = written(&world_to_skip());
    let line = "  group: ci.yml-${{ github.ref == 'refs/heads/main' && github.run_id || github.event.pull_request.number || github.ref }} # added by preci hosted\n  cancel-in-progress: true # added by preci hosted\n";
    assert!(text.contains(line), "{text}");
}

/// The plan ends with three numbers, below the change itself.
#[test]
fn the_plan_ends_with_what_everybody_gets() {
    let w = world_to_skip();
    let other = if runner() == "ubuntu-latest" {
        "macos-latest"
    } else {
        "ubuntu-latest"
    };
    let text = format!(
        "{}  other:\n    runs-on: {other}\n    steps:\n      - run: npm test\n  deploy:\n    environment: prod\n    runs-on: ubuntu-latest\n    steps:\n      - run: ./deploy.sh\n  odd:\n    runs-on: {}\n    steps:\n      - uses: acme/thing@v1\n",
        CHECKS.replace("ubuntu-latest", runner()),
        runner()
    );
    w.workflows(&[("CI", "ci.yml", &text)]);
    let said = all(&w.person(&["hosted"], "no"));
    // The release workflow has a job, too.
    let end = &said[said.find("+     if: ${{").expect(&said)..];
    for line in [
        "GitHub can skip from now on: 1 job",
        "GitHub keeps running: 4 jobs (1 for another system, 2 with a deploy, a release or write access, 1 that preci doesn't fully understand)",
        "Somebody without preci gets everything: 5 jobs",
    ] {
        assert!(end.contains(line), "{line}: {said}");
    }
}

/// What a command puts there is a tool, too.
#[test]
fn the_plan_shows_the_commands_that_prepare_a_job() {
    let w = world_to_skip();
    let text = CHECKS.replace("ubuntu-latest", runner()).replace(
        "      - run: npm test\n",
        "      - uses: actions/setup-node@v4\n        with: {node-version-file: .nvmrc}\n      - run: npm install -g typescript@3\n      - run: npm test\n",
    );
    w.workflows(&[("CI", "ci.yml", &text)]);
    w.fx.write(".nvmrc", "18.1.2\n");
    let said = all(&w.person(&["hosted"], "no"));
    let line = said.lines().find(|l| l.contains("ci.yml/test")).unwrap();
    assert!(line.contains("skipped"), "{said}");
    assert!(
        line.contains("npm install -g typescript@3") && line.contains("18.1.2"),
        "{said}"
    );
}

/// One line says where CI runs, for each of the three answers.
#[test]
fn status_names_the_choice() {
    let status = |w: &World| {
        let said = all(&w.preci(&["status"]));
        let lines: Vec<String> = said
            .lines()
            .filter(|l| l.contains("CI runs"))
            .map(String::from)
            .collect();
        assert_eq!(lines.len(), 1, "{said}");
        lines[0].clone()
    };
    let w = world_to_skip();
    let both = status(&w);
    assert!(
        both.contains("everything again on GitHub") && both.contains("preci hosted"),
        "{both}"
    );
    written(&w);
    git(&w, &["add", "-A"]);
    git(&w, &["commit", "-q", "-m", "skip"]);
    let first = status(&w);
    assert!(first.contains("only what didn't pass here"), "{first}");
    let w = World::new();
    w.person(&["hosted", "off"], "yes");
    let only = status(&w);
    assert!(
        only.contains("only on this laptop") && only.contains("preci hosted on"),
        "{only}"
    );
}
