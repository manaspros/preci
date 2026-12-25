//! Starting with shared checks, adding and removing parts, and proposing from a fork. Without a
//! server, a login or the network: github.com is a folder of bare repos, and `gh` is a stub.
#![cfg(debug_assertions)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use preci_core::config::parse_config;
use preci_stubs::gh_path;
use preci_testkit::{preci_command, sandboxed};
use serde_json::{Value, json};
use tempfile::TempDir;

const NAMES: [&str; 22] = [
    "claude", "codex", "copilot", "cursor", "grok", "droid", "devin", "qwen", "skill", "git-hook",
    "mcp", "guard", "flaky", "signoff", "ci", "stats", "fix", "memory", "shared", "evals", "hosts",
    "server",
];

fn text(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

struct World {
    tmp: TempDir,
}

impl World {
    /// `work` is a clone of `acme/app` with these files on `main`.
    fn new(files: &[(&str, &str)]) -> World {
        let w = World {
            tmp: tempfile::tempdir().unwrap(),
        };
        for dir in ["work", "config", "home", "bin", "forge"] {
            fs::create_dir_all(w.path(dir)).unwrap();
        }
        let forge = w.path("forge").display().to_string().replace('\\', "/");
        let forge = format!("file:///{}/", forge.trim_start_matches('/'));
        let config = format!(
            "[url \"{forge}\"]\n\tinsteadOf = https://github.com/\n\tinsteadOf = ssh://git@github.com/\n[user]\n\tname = t\n\temail = t@example.com\n[core]\n\tautocrlf = false\n"
        );
        fs::write(w.path("gitconfig"), config).unwrap();
        let gh = if cfg!(windows) { "gh.exe" } else { "gh" };
        preci_testkit::install_program(gh_path(), w.path("bin").join(gh));
        w.git("work", &["init", "-q", "-b", "main"]);
        w.write("README.md", "hello\n");
        for (path, content) in files {
            w.write(path, content);
        }
        w.git("work", &["add", "-A"]);
        w.git("work", &["commit", "-q", "-m", "x"]);
        w.publish("origin", "acme/app");
        w
    }

    fn path(&self, name: &str) -> PathBuf {
        self.tmp.path().join(name)
    }

    /// A bare repo that holds `main`, and a remote for it.
    fn publish(&self, remote: &str, slug: &str) {
        let bare = format!("forge/{slug}.git");
        fs::create_dir_all(self.path(&bare)).unwrap();
        self.git(&bare, &["init", "-q", "--bare", "-b", "main"]);
        let url = format!("https://github.com/{slug}.git");
        self.git("work", &["remote", "add", remote, &url]);
        self.git("work", &["push", "-q", remote, "HEAD:refs/heads/main"]);
    }

    fn write(&self, name: &str, content: &str) {
        let path = self.path("work").join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }

    fn preci_yml(&self) -> Option<String> {
        fs::read_to_string(self.path("work/.preci.yml")).ok()
    }

    fn git(&self, dir: &str, args: &[&str]) -> String {
        let out = sandboxed("git")
            .arg("-C")
            .arg(self.path(dir))
            .args(args)
            .env("GIT_CONFIG_GLOBAL", self.path("gitconfig"))
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {}", text(&out));
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut cmd = preci_command();
        let rest = std::env::var_os("PATH").unwrap_or_default();
        let dirs = std::iter::once(self.path("bin")).chain(std::env::split_paths(&rest));
        cmd.args(args)
            .current_dir(self.path("work"))
            .env("PATH", std::env::join_paths(dirs).unwrap())
            .env("PRECI_CONFIG_DIR", self.path("config"))
            .env("PRECI_HOME", self.path("home"))
            .env("GIT_CONFIG_GLOBAL", self.path("gitconfig"))
            .env("PRECI_STUB_GH_ANSWERS", self.path("answers.json"));
        cmd
    }

    #[track_caller]
    fn ok(&self, args: &[&str]) -> String {
        let out = self.command(args).output().unwrap();
        assert_eq!(out.status.code(), Some(0), "{args:?}: {}", text(&out));
        text(&out)
    }

    #[track_caller]
    fn refused(&self, args: &[&str]) -> String {
        let out = self.command(args).output().unwrap();
        assert_eq!(out.status.code(), Some(1), "{args:?}: {}", text(&out));
        let said = text(&out);
        assert!(said.contains('`'), "names a command: {said}");
        said
    }

    fn answers(&self, answers: &Value) {
        fs::write(self.path("answers.json"), answers.to_string()).unwrap();
    }

    /// The arguments of the `gh pr create` that ran.
    fn pr(&self) -> Vec<String> {
        let calls = fs::read_to_string(self.path("answers.json.calls")).unwrap();
        let calls = calls
            .lines()
            .map(|l| serde_json::from_str::<Vec<String>>(l).unwrap());
        let mut prs = calls.filter(|call| call.starts_with(&["pr".into(), "create".into()]));
        let pr = prs.next().expect("a pull request was opened");
        assert!(prs.next().is_none());
        pr
    }

    fn branches(&self, slug: &str) -> Vec<String> {
        let list = [
            "for-each-ref",
            "--format=%(refname:short)",
            "refs/heads/preci",
        ];
        let found = self.git(&format!("forge/{slug}.git"), &list);
        found.lines().map(str::to_string).collect()
    }
}

fn arg<'a>(args: &'a [String], name: &str) -> &'a str {
    let at = args.iter().position(|a| a == name).unwrap();
    &args[at + 1]
}

/// Every file below `dir`.
fn files(dir: &Path) -> Vec<PathBuf> {
    let mut all = Vec::new();
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        match entry.path() {
            path if path.is_dir() => all.extend(files(&path)),
            path => all.push(path),
        }
    }
    all.sort();
    all
}

// ---- init and the central repo ----------------------------------------------------------------

#[test]
fn init_can_name_shared_checks() {
    let w = World::new(&[("package.json", r#"{"scripts":{"test":"vitest run"}}"#)]);
    let said = w.ok(&["init", "--yes", "--shared", "acme/ci-checks"]);
    assert!(
        said.contains("acme/ci-checks") && said.contains("preci propose"),
        "{said}"
    );
    let yml = w.preci_yml().unwrap();
    let config = parse_config(&yml).unwrap();
    assert!(yml.contains("\nshared: acme/ci-checks\n"), "{yml}");
    assert!(config.checks.contains_key("test"), "{yml}");
}

#[test]
fn init_with_shared_checks_needs_no_checks_of_its_own() {
    let w = World::new(&[]);
    w.refused(&["init", "--yes"]);
    w.ok(&["init", "--yes", "--shared", "git.acme.test/acme/ci"]);
    let config = parse_config(&w.preci_yml().unwrap()).unwrap();
    assert!(config.checks.is_empty() && config.shared.is_some());
}

#[test]
fn a_name_that_is_no_repo_is_refused_and_not_repeated() {
    let w = World::new(&[]);
    for name in [
        "https://me:hunter2@github.com/a/b",
        "ext::sh -c x",
        "-u/x",
        "../ci",
        "ci",
    ] {
        for args in [
            vec!["init", "--yes", &*format!("--shared={name}")],
            vec!["add", "shared", "--", name],
        ] {
            let said = w.refused(&args);
            assert!(!said.contains("hunter2"), "{said}");
        }
    }
    assert!(w.preci_yml().is_none());
}

#[test]
fn one_command_makes_the_central_repo_and_publishes_nothing() {
    let w = World::new(&[]);
    let said = w.ok(&["policy", "init", "acme/ci-checks"]);
    for next in [
        "gh repo create acme/ci-checks --private --source ci-checks --push",
        "preci add shared acme/ci-checks",
        "preci propose",
    ] {
        assert!(said.contains(next), "{next}: {said}");
    }
    assert!(!w.path("answers.json.calls").exists(), "gh was not started");
    let dir = w.path("work/ci-checks");
    let written: Vec<String> = ["org.yml", "README.md", "quarantine.yml"]
        .map(|name| fs::read_to_string(dir.join(name)).unwrap())
        .into();
    assert!(
        written.iter().all(|text| !text.contains("your-org")),
        "{written:?}"
    );
    assert!(written[1].contains("shared: acme/ci-checks"));
    assert!(!dir.join(".github/workflows/release.yml").exists());
    assert_eq!(w.git("work/ci-checks", &["status", "--porcelain"]), "");
    w.ok(&["policy", "check", "ci-checks"]);
    // Nothing runs in a repo that uses it as it is: nobody chose a check yet.
    assert!(!written[0].contains("\nchecks:"), "{}", written[0]);
    w.refused(&["policy", "init", "acme/ci-checks"]);
}

// ---- parts ------------------------------------------------------------------------------------

/// The `on` or `off` of every part that `preci add` lists.
fn listed(w: &World) -> Vec<(String, bool)> {
    let said = w.ok(&["add"]);
    let rows = said.lines().filter_map(|line| {
        let mut words = line.split_whitespace();
        let on = match words.next()? {
            "on" => true,
            "off" => false,
            _ => return None,
        };
        let name = words.next()?;
        assert!(words.next().is_some(), "says what it does: {line}");
        Some((name.to_string(), on))
    });
    rows.collect()
}

#[test]
fn add_without_a_name_lists_every_part_and_nothing_is_on_that_was_not_chosen() {
    let w = World::new(&[]);
    let list = listed(&w);
    let mut names: Vec<&str> = list.iter().map(|(name, _)| name.as_str()).collect();
    names.sort_unstable();
    let mut all = NAMES;
    all.sort_unstable();
    assert_eq!(names, all);
    // These two are what a plain `preci run` does.
    let on: Vec<&str> = list.iter().filter(|p| p.1).map(|p| p.0.as_str()).collect();
    assert_eq!(on, ["guard", "flaky"]);
    assert_eq!(files(&w.path("home")), Vec::<PathBuf>::new());
    assert_eq!(files(&w.path("config")), Vec::<PathBuf>::new());
}

#[test]
fn setup_names_every_part() {
    let w = World::new(&[]);
    let said = w.ok(&["setup"]);
    assert!(said.contains("\nAlready on: guard, flaky.\n"), "{said}");
    for name in NAMES {
        let command = said.contains(&format!("preci add {name}"));
        let on = ["guard", "flaky"].contains(&name);
        assert!(command != on, "{name}: {said}");
    }
}

#[test]
fn every_part_can_be_added_and_removed_or_says_how() {
    let w = World::new(&[("package.json", "{}")]);
    for name in NAMES {
        for verb in ["add", "remove"] {
            let out = w.command(&[verb, name]).output().unwrap();
            let said = text(&out);
            assert!(
                said.contains("preci") && said.contains('`'),
                "{verb} {name}: {said}"
            );
        }
    }
    let on: Vec<String> = listed(&w)
        .into_iter()
        .filter(|p| p.1)
        .map(|p| p.0)
        .collect();
    assert_eq!(on, [""; 0], "guard and flaky were turned off, too");
}

#[test]
fn an_agents_part_leaves_nothing_behind() {
    for part in ["codex", "copilot", "cursor", "git-hook", "signoff"] {
        let w = World::new(&[]);
        let hooks = || files(&w.path("work/.git/hooks"));
        let before = hooks();
        w.ok(&["add", part]);
        assert!(listed(&w).contains(&(part.to_string(), true)), "{part}");
        w.ok(&["remove", part]);
        assert!(listed(&w).contains(&(part.to_string(), false)), "{part}");
        assert_eq!(files(&w.path("home")), Vec::<PathBuf>::new(), "{part}");
        assert_eq!(hooks(), before, "{part}");
    }
}

#[test]
fn shared_checks_go_in_and_out_of_the_file_and_leave_the_rest() {
    let mine = "# Ours\nversion: 1\n\nchecks:\n  # Quick\n  unit: { run: [npm, test] }\n";
    let w = World::new(&[(".preci.yml", mine)]);
    assert!(
        w.refused(&["add", "shared"])
            .contains("preci add shared acme/ci-checks")
    );
    let dry = w.ok(&["add", "shared", "acme/ci", "--dry-run"]);
    assert!(dry.contains("+shared: acme/ci"), "{dry}");
    assert_eq!(w.preci_yml().unwrap(), mine);

    let said = w.ok(&["add", "shared", "Acme/CI"]);
    assert!(
        said.contains("preci propose") && said.contains("preci approve policy"),
        "{said}"
    );
    let with = mine.replace("version: 1\n", "version: 1\nshared: acme/ci\n");
    assert_eq!(w.preci_yml().unwrap(), with);
    assert!(listed(&w).contains(&("shared".into(), true)));
    assert!(w.ok(&["add", "shared", "acme/ci"]).contains("already"));

    w.ok(&["remove", "shared"]);
    assert_eq!(w.preci_yml().unwrap(), mine);
    assert!(listed(&w).contains(&("shared".into(), false)));
    w.refused(&["remove", "shared"]);
}

#[test]
fn a_file_that_only_named_shared_checks_goes_with_them() {
    let w = World::new(&[]);
    w.ok(&["add", "shared", "acme/ci"]);
    w.ok(&["remove", "shared"]);
    assert_eq!(w.preci_yml(), None);
    assert_eq!(files(&w.path("config")), Vec::<PathBuf>::new());
}

#[test]
fn evals_are_taken_out_and_other_checks_stay() {
    let eval = "  bot:\n    run: [npx, promptfoo, eval]\n    kind: eval\n    eval:\n      tool: promptfoo\n      budget: { tokens: 1000 }\n";
    let mine = format!("version: 1\nchecks:\n  unit: {{ run: [npm, test] }}\n{eval}");
    let w = World::new(&[(".preci.yml", &mine)]);
    assert!(listed(&w).contains(&("evals".into(), true)));
    w.ok(&["remove", "evals"]);
    assert_eq!(w.preci_yml().unwrap(), mine.replace(eval, ""));
    assert!(listed(&w).contains(&("evals".into(), false)));

    // What it shows as an example can be used as it is.
    let said = w.ok(&["add", "evals"]);
    let from = said.find("checks:").unwrap();
    let to = said[from..].find("\n\n").unwrap();
    parse_config(&said[from..from + to]).unwrap();
}

#[test]
fn hosts_and_server_are_off_after_they_are_removed() {
    let key = preci_attest::keys::SecretKey::generate()
        .public()
        .to_string();
    let org = format!("org:\n  server: https://preci.acme.test\n  bundle_keys:\n    - \"{key}\"\n");
    let mine = "version: 1\nchecks:\n  unit: { run: [npm, test] }\n";
    let w = World::new(&[]);
    w.write(".preci.yml", &format!("{mine}{org}"));
    let hosts = w.path("config/preci/trusted-hosts.json");
    fs::create_dir_all(hosts.parent().unwrap()).unwrap();
    let server = "https://preci.acme.test";
    let trust = json!({"servers": {server: {"server": server, "keys": ["k"], "repos": ["github.com/acme/"], "at": 1}}});
    fs::write(&hosts, trust.to_string()).unwrap();
    for part in ["hosts", "server"] {
        assert!(listed(&w).contains(&(part.into(), true)), "{part}");
        w.ok(&["remove", part]);
        assert!(listed(&w).contains(&(part.into(), false)), "{part}");
    }
    assert!(!hosts.exists());
    assert_eq!(w.preci_yml().unwrap(), mine);
}

// ---- propose with forks -----------------------------------------------------------------------

const PR: &str = "https://github.com/acme/ci/pull/7";

/// A clone of the central repo.
fn central() -> World {
    let org = "name: acme\nallow: [[npm]]\nchecks:\n  unit: { run: [npm, test] }\n";
    World::new(&[("org.yml", org)])
}

const EDITED: &str = "name: acme\nallow: [[npm]]\nchecks:\n  unit: { run: [npm, run, unit] }\n";

#[test]
fn who_cannot_push_to_the_central_repo_proposes_from_a_fork() {
    let w = central();
    // The fork exists on GitHub once it is asked for.
    w.publish("fork", "me/app-1");
    w.git("work", &["remote", "remove", "fork"]);
    w.answers(&json!({
        "auth status": "ok",
        "api repos/acme/app": {"fork": false, "owner": {"login": "acme"}, "permissions": {"push": false}},
        "api --method POST repos/acme/app/forks": {"full_name": "me/app-1"},
        "pr create": PR,
    }));
    w.write("org.yml", EDITED);
    let said = w.ok(&["propose"]);
    assert!(said.contains(PR), "{said}");
    assert_eq!(w.branches("acme/app"), [""; 0]);
    let pushed = w.branches("me/app-1");
    assert_eq!(pushed.len(), 1);
    let pr = w.pr();
    assert_eq!(arg(&pr, "--repo"), "acme/app");
    assert_eq!(arg(&pr, "--head"), format!("me:{}", pushed[0]));
    assert_eq!(arg(&pr, "--base"), "main");
}

#[test]
fn a_clone_of_a_fork_proposes_to_the_repo_it_came_from() {
    let w = central();
    w.publish("upstream", "big/ci");
    w.answers(&json!({
        "auth status": "ok",
        "api repos/acme/app": {"fork": true, "owner": {"login": "acme"},
            "parent": {"full_name": "big/ci"}, "permissions": {"push": true}},
        "pr create": PR,
    }));
    w.write("org.yml", EDITED);
    w.ok(&["propose"]);
    let pushed = w.branches("acme/app");
    assert_eq!((pushed.len(), w.branches("big/ci").len()), (1, 0));
    let pr = w.pr();
    assert_eq!(arg(&pr, "--repo"), "big/ci");
    assert_eq!(arg(&pr, "--head"), format!("acme:{}", pushed[0]));
}

#[test]
fn a_fork_without_a_remote_for_its_parent_is_a_repo_of_its_own() {
    let w = central();
    w.answers(&json!({
        "auth status": "ok",
        "api repos/acme/app": {"fork": true, "owner": {"login": "acme"},
            "parent": {"full_name": "big/ci"}, "permissions": {"push": true}},
        "pr create": PR,
    }));
    w.write("org.yml", EDITED);
    w.ok(&["propose"]);
    let pr = w.pr();
    assert_eq!(arg(&pr, "--repo"), "acme/app");
    assert_eq!(arg(&pr, "--head"), w.branches("acme/app")[0]);
}

#[test]
fn a_fork_that_cannot_be_made_says_what_to_run() {
    let w = central();
    w.answers(&json!({
        "auth status": "ok",
        "api repos/acme/app": {"fork": false, "permissions": {"push": false}},
    }));
    w.write("org.yml", EDITED);
    let said = w.refused(&["propose"]);
    assert!(said.contains("gh repo fork acme/app"), "{said}");
}
