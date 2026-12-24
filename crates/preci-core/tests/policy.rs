//! Repo names, policy layers, merge rules and the command allow-list.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use preci_core::config::{Config, GuardMode, Mode, parse_config};
use preci_core::git::Repo;
use preci_core::policy::{
    Effective, PolicyError, PolicyLayer, PolicySet, Stage, check_names, effective, json_schema,
};
use preci_core::repo_name::RepoName;

fn name(s: &str) -> RepoName {
    RepoName::parse(s).unwrap_or_else(|| panic!("`{s}` names a repo"))
}

#[test]
fn repo_name_forms_are_one_repo() {
    let forms = [
        "Acme/App",
        "github.com/acme/app",
        "https://github.com/Acme/App.git",
        "https://github.com/acme/app/",
        "https://user:secret@github.com/acme/app.git",
        "https://www.github.com/acme/app",
        "git@github.com:acme/app",
        "git@github.com:Acme/App.git",
        "github.com:acme/app.git",
        "ssh://git@github.com/acme/app.git",
        "ssh://git@github.com:22/acme/app.git",
        "ssh://git@ssh.github.com:443/acme/app.git",
        " https://github.com/acme/app.git\n",
    ];
    for form in forms {
        let repo = name(form);
        assert_eq!(repo, name("acme/app"), "{form}");
        assert_eq!(repo.to_string(), "github.com/acme/app", "{form}");
        assert_eq!(repo.slug(), "acme/app", "{form}");
    }
    assert_eq!(
        name("https://git.acme.test:443/Acme/App").to_string(),
        "git.acme.test/acme/app"
    );
    assert_ne!(name("https://git.acme.test/acme/app"), name("acme/app"));
    assert_ne!(name("acme/app"), name("acme/app2"));
}

#[test]
fn things_that_are_not_a_hosted_repo_have_no_name() {
    for text in [
        "",
        "app",
        "/srv/git/app.git",
        "../acme/app",
        "../app",
        "./app",
        "C:/src/app",
        "C:\\src\\app",
        "file:///srv/git/app.git",
        "https://github.com/acme",
        "https://github.com/acme/app/pull/3",
        "https://github.com//app",
        "https://github.com/acme/.git",
        "https://github.com/acme/app?x=1",
        "acme/app b",
    ] {
        assert_eq!(RepoName::parse(text), None, "{text:?}");
    }
}

/// A name has no room for a port, so the repo would pass for one on the forge without it.
#[test]
fn a_web_address_with_its_own_port_has_no_name() {
    for text in [
        "https://git.acme.test:8443/acme/app",
        "http://git.acme.test:8080/acme/app.git",
        "https://git.acme.test:80/acme/app",
        "https://me:secret@git.acme.test:8443/acme/app",
        "https://git.acme.test:x/acme/app",
    ] {
        assert_eq!(RepoName::parse(text), None, "{text}");
    }
    for text in [
        "http://git.acme.test:80/acme/app",
        // The port of SSH says nothing about the web address.
        "ssh://git@git.acme.test:2222/acme/app.git",
    ] {
        assert_eq!(name(text).to_string(), "git.acme.test/acme/app", "{text}");
    }
    // Only this computer can have those.
    assert_eq!(
        name("http://127.0.0.1:4711/acme/app").to_string(),
        "127.0.0.1/acme/app"
    );
}

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .expect("git runs");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn remote_name_comes_from_the_configured_url() {
    let dir = tempfile::tempdir().expect("tempdir");
    let p = dir.path();
    git(p, &["init", "-q", "-b", "main"]);
    let repo = Repo::discover(p).expect("discover").expect("is a repo");
    let of = |remote: &str| RepoName::of_remote(&repo, remote).map(|n| n.to_string());
    assert_eq!(of("origin"), None);

    // A mirror that `insteadOf` points at doesn't change which repo this is.
    git(
        p,
        &["config", "remote.origin.url", "https://github.com/Acme/App"],
    );
    git(
        p,
        &[
            "config",
            "url.https://mirror.test/cache/.insteadOf",
            "https://github.com/",
        ],
    );
    assert_eq!(of("origin").as_deref(), Some("github.com/acme/app"));

    // A shorthand is only a name for the real host, so there the rewrite does count.
    git(p, &["config", "remote.short.url", "gh:acme/app"]);
    git(p, &["config", "url.git@github.com:.insteadOf", "gh:"]);
    assert_eq!(of("short").as_deref(), Some("github.com/acme/app"));

    git(
        p,
        &[
            "config",
            "remote.origin.pushurl",
            "git@github.com:acme/fork",
        ],
    );
    assert_eq!(of("origin").as_deref(), Some("github.com/acme/fork"));

    // `owner/name` as a remote is a folder on disk, not a repo on GitHub.
    git(p, &["config", "remote.folder.url", "acme/app"]);
    assert_eq!(of("folder"), None);
}

// ---- policy ------------------------------------------------------------------

/// Commands used below, all on the allow-list. `npm test` is there whole, for use in a shell.
const ALLOW: &str = "allow: [[npm], [npm, test], [npx], [gitleaks], [make]]\n";

/// A policy from `(path, YAML)` pairs. `org.yml` gets its name and allow-list added.
fn policy(files: &[(&str, &str)]) -> PolicySet {
    let files = files
        .iter()
        .map(|(path, yaml)| {
            let head = match *path {
                "org.yml" => format!("name: acme\n{ALLOW}"),
                _ => String::new(),
            };
            (path.to_string(), format!("{head}{yaml}"))
        })
        .collect();
    PolicySet::from_files(&files).unwrap_or_else(|e| panic!("policy parses: {e}"))
}

fn from_file(path: &str, yaml: &str) -> Result<PolicySet, PolicyError> {
    let mut files = BTreeMap::from([("org.yml".to_string(), "name: acme\n".to_string())]);
    files.insert(path.to_string(), yaml.to_string());
    PolicySet::from_files(&files)
}

fn preci_yml(yaml: &str) -> Config {
    parse_config(yaml).expect("`.preci.yml` parses")
}

fn try_app(set: &PolicySet, yaml: &str) -> Result<Effective, PolicyError> {
    effective(set, &name("acme/app"), &preci_yml(yaml))
}

/// What `acme/app` gets from `set` and its own `.preci.yml`.
fn app(set: &PolicySet, yaml: &str) -> Effective {
    try_app(set, yaml).unwrap_or_else(|e| panic!("names are known: {e}"))
}

/// The one problem in `set`, which must contain every one of `parts`.
fn assert_problem(set: &PolicySet, parts: &[&str]) {
    let problems = set.problems();
    assert_eq!(problems.len(), 1, "{problems:#?}");
    for part in parts {
        assert!(
            problems[0].contains(part),
            "no `{part}` in: {}",
            problems[0]
        );
    }
    assert!(
        problems[0].contains("`preci policy check`"),
        "{}",
        problems[0]
    );
}

const SECRETS: &str = "checks: {secrets: {run: [gitleaks, detect]}}\n";

#[test]
fn two_repos_inherit_org_check() {
    let set = policy(&[("org.yml", SECRETS)]);
    assert_eq!(set.problems(), Vec::<String>::new());
    let one = effective(&set, &name("acme/web"), &preci_yml("")).expect("names are known");
    let two = effective(
        &set,
        &name("acme/api"),
        &preci_yml("checks: {unit: {run: [make, test]}}"),
    )
    .expect("names are known");
    assert_eq!(one.config.checks["secrets"], two.config.checks["secrets"]);
    assert!(one.config.checks["secrets"].required);
    assert_eq!(one.config.checks.len(), 1);
    assert_eq!(two.config.checks.len(), 2);
    assert_eq!(two.from_policy, BTreeSet::from(["secrets".to_string()]));
    assert_eq!(two.notes, Vec::<String>::new());
}

#[test]
fn teams_and_repo_files_reach_only_their_repos() {
    let set = policy(&[
        ("org.yml", SECRETS),
        (
            "teams/pay.yml",
            "repos: [App, acme/api]\nchecks: {pci: {run: [make, pci]}}",
        ),
        ("repos/App.yml", "checks: {e2e: {run: [make, e2e]}}"),
    ]);
    let checks = |repo: &str| -> Vec<String> {
        let e = effective(&set, &name(repo), &preci_yml("")).expect("names are known");
        e.config.checks.keys().cloned().collect()
    };
    assert_eq!(checks("acme/app"), ["secrets", "pci", "e2e"]);
    assert_eq!(checks("acme/api"), ["secrets", "pci"]);
    assert_eq!(checks("acme/web"), ["secrets"]);
    // The same name under another owner is another repo.
    assert_eq!(checks("other/app"), ["secrets"]);
}

/// An org check with every field set away from its default.
const FULL: &str = "allow_env: [CI]
checks:
  lint: {run: [npm, run, lint]}
  other: {run: [npm, run, other]}
  test:
    run: [npm, test]
    cwd: web
    env: {CI: '1'}
    timeout: 5m
    depends_on: [lint]
    paths: ['src/**']
    report: {format: junit, path: out.xml}
    parser: tsc
    rerun_failed: 1
    os: [linux]
    kind: test
";

/// `(field, what a lower layer writes for `test`)`, each one a change to the org's check.
const LOOSER: [(&str, &str); 14] = [
    ("run", "run: [npm, run, noop]"),
    ("shell", "run: [npm, test], shell: true"),
    ("cwd", "run: [npm, test], cwd: empty"),
    ("env", "run: [npm, test], env: {CI: '0'}"),
    ("timeout", "run: [npm, test], timeout: 9h"),
    ("depends_on", "run: [npm, test], depends_on: [other]"),
    ("paths", "run: [npm, test], paths: ['docs/**']"),
    (
        "report",
        "run: [npm, test], report: {format: junit, path: old.xml}",
    ),
    ("parser", "run: [npm, test], parser: generic"),
    ("rerun_failed", "run: [npm, test], rerun_failed: 9"),
    ("required", "run: [npm, test], required: false"),
    ("where", "run: [npm, test], where: remote"),
    ("os", "run: [npm, test], os: [windows]"),
    ("kind", "run: [npm, test], kind: lint"),
];

/// A file whose check `test` is `body`, with the other checks that `body` may depend on.
fn lower(body: &str) -> String {
    format!("checks: {{other: {{run: [npm, run, other]}}, test: {{{body}}}}}")
}

#[test]
fn lower_layer_cannot_loosen() {
    let set = policy(&[("org.yml", FULL)]);
    let org = app(&set, "").config.checks["test"].clone();
    for (field, body) in LOOSER {
        let got = app(&set, &lower(body));
        let mut kept = got.config.checks["test"].clone();
        if field != "rerun_failed" {
            // Leaving `kind` out means no re-runs, which is stricter and so allowed.
            kept.rerun_failed = org.rerun_failed;
        }
        assert_eq!(kept, org, "{field}");
        assert_eq!(got.notes.len(), 1, "{field}: {:#?}", got.notes);
        for part in [".preci.yml", "`test`", &format!("`{field}`"), "org.yml"] {
            assert!(got.notes[0].contains(part), "{field}: {}", got.notes[0]);
        }
        assert!(
            got.notes[0].ends_with("`preci propose`."),
            "{}",
            got.notes[0]
        );

        // The same change in a policy file doesn't compile.
        let bad = policy(&[("org.yml", FULL), ("repos/app.yml", &lower(body))]);
        assert_problem(&bad, &["repos/app.yml", "`test`", field, "org.yml"]);
        // And if it is used anyway, the org's value still wins.
        let used = app(&bad, "").config.checks["test"].clone();
        assert_eq!(used.run, org.run, "{field}");
        assert_eq!(used.required, org.required, "{field}");
    }
}

#[test]
fn replaces_cannot_be_changed_by_a_lower_layer() {
    let hosted =
        "hosted: [{id: ci.yml/a, name: a, os: linux}, {id: ci.yml/b, name: b, os: linux}]\n";
    let org = format!("{hosted}checks: {{test: {{run: [npm, test], replaces: [ci.yml/a]}}}}");
    let set = policy(&[("org.yml", &org)]);
    let got = app(
        &set,
        &format!("{hosted}checks: {{test: {{run: [npm, test], replaces: [ci.yml/a, ci.yml/b]}}}}"),
    );
    assert_eq!(got.config.checks["test"].replaces, ["ci.yml/a"]);
    assert_eq!(got.notes.len(), 1, "{:#?}", got.notes);
}

#[test]
fn restating_a_check_without_every_field_changes_nothing() {
    let set = policy(&[("org.yml", FULL)]);
    let org = app(&set, "");
    let got = app(&set, "checks: {test: {run: [npm, test], kind: test}}");
    assert_eq!(got.config.checks, org.config.checks);
    assert_eq!(got.notes, Vec::<String>::new());
}

const OVERRIDABLE: &str = "checks: {test: {run: [npm, test], timeout: 5m, overridable: [timeout]}}";

#[test]
fn overridable_field_can_change() {
    let set = policy(&[("org.yml", OVERRIDABLE)]);
    let got = app(
        &set,
        "checks: {test: {run: [npm, run, noop], timeout: 20m}}",
    );
    let test = &got.config.checks["test"];
    assert_eq!(test.timeout, Some(Duration::from_secs(20 * 60)));
    assert_eq!(test.run, ["npm", "test"]);
    assert_eq!(got.notes.len(), 1, "{:#?}", got.notes);
    assert!(got.notes[0].contains("`run`"), "{}", got.notes[0]);
}

#[test]
fn run_and_shell_change_together_or_not_at_all() {
    // Taking the new `run` without its `shell` would make a command nobody wrote.
    let set = policy(&[(
        "org.yml",
        "checks: {test: {run: [npm, test], overridable: [run]}}",
    )]);
    let got = app(&set, "checks: {test: {run: npm test && true, shell: true}}");
    assert_eq!(got.config.checks["test"].run, ["npm", "test"]);
    assert!(!got.config.checks["test"].shell);
    let got = app(&set, "checks: {test: {run: [npm, run, unit]}}");
    assert_eq!(got.config.checks["test"].run, ["npm", "run", "unit"]);

    // An org shell command replaced by an argument list, with both fields open.
    let set = policy(&[(
        "org.yml",
        "checks: {test: {run: make x, shell: true, overridable: [run, shell]}}",
    )]);
    let got = app(&set, "checks: {test: {run: [npm, test]}}");
    assert_eq!(got.config.checks["test"].run, ["npm", "test"]);
    assert!(!got.config.checks["test"].shell);
}

#[test]
fn a_lower_layer_cannot_open_more_fields() {
    let repo = "checks: {test: {run: [npm, test], overridable: [timeout, run]}}";
    let set = policy(&[("org.yml", OVERRIDABLE), ("repos/app.yml", repo)]);
    assert_problem(&set, &["repos/app.yml", "`test`", "overridable", "org.yml"]);
    let got = app(&set, "checks: {test: {run: [npm, run, noop]}}");
    assert_eq!(got.config.checks["test"].run, ["npm", "test"]);
}

#[test]
fn tightening_is_always_allowed() {
    let set = policy(&[
        (
            "org.yml",
            "checks: {test: {run: [npm, test], required: false, rerun_failed: 3}}",
        ),
        (
            "repos/app.yml",
            "checks: {test: {run: [npm, test], required: true, rerun_failed: 2}}",
        ),
    ]);
    assert_eq!(set.problems(), Vec::<String>::new());
    let got = app(&set, "checks: {test: {run: [npm, test], rerun_failed: 0}}");
    assert!(got.config.checks["test"].required);
    assert_eq!(got.config.checks["test"].rerun_failed, 0);
    assert_eq!(got.notes, Vec::<String>::new());
}

#[test]
fn mode_and_stage_only_get_stricter() {
    let modes = [
        ("async", Mode::Async),
        ("warn", Mode::Warn),
        ("block", Mode::Block),
    ];
    for (i, (upper, upper_mode)) in modes.iter().enumerate() {
        let set = policy(&[("org.yml", &format!("mode: {upper}\nguard: block"))]);
        for (j, (lower, lower_mode)) in modes.iter().enumerate() {
            let got = app(&set, &format!("mode: {lower}\nguard: block"));
            let want = if j > i { lower_mode } else { upper_mode };
            assert_eq!(got.config.mode, *want, "{upper} then {lower}");
            assert_eq!(got.notes.len(), usize::from(j < i), "{:#?}", got.notes);
        }
    }

    let stages = [Stage::Draft, Stage::Report, Stage::Enforce];
    let words = ["draft", "report", "enforce"];
    for i in 0..3 {
        for j in 0..3 {
            let set = policy(&[
                ("org.yml", &format!("stage: {}", words[i])),
                ("repos/app.yml", &format!("stage: {}", words[j])),
            ]);
            assert_eq!(app(&set, "").stage, stages[i.max(j)]);
            assert_eq!(set.problems().len(), usize::from(j < i));
        }
    }
    assert_eq!(app(&policy(&[("org.yml", "")]), "").stage, Stage::Draft);
    let set = policy(&[("org.yml", "mode: block"), ("repos/app.yml", "mode: warn")]);
    assert_problem(&set, &["repos/app.yml", "mode", "warn", "block", "org.yml"]);
}

#[test]
fn a_file_without_mode_or_guard_has_no_opinion() {
    let set = policy(&[
        ("org.yml", "mode: warn"),
        ("repos/app.yml", "stage: report"),
    ]);
    let silent = app(&set, "checks: {t: {run: [x]}}");
    assert_eq!(silent.config.mode, Mode::Warn);
    assert_eq!(silent.config.guard, GuardMode::Warn);
    let written = app(&set, "mode: block\nchecks: {t: {run: [x]}}");
    assert_eq!(written.config.mode, Mode::Block);
    assert_eq!(written.config.guard, GuardMode::Block);

    // With no opinion anywhere, the defaults of `.preci.yml` apply, and so does its own setting.
    let set = policy(&[("org.yml", "")]);
    assert_eq!(app(&set, "").config.mode, Mode::Block);
    assert_eq!(app(&set, "").config.guard, GuardMode::Block);
    assert_eq!(app(&set, "mode: warn").config.mode, Mode::Warn);
    assert_eq!(app(&set, "mode: warn").config.guard, GuardMode::Warn);
}

#[test]
fn guard_only_tightens() {
    let warn = policy(&[("org.yml", "guard: warn")]);
    let got = app(&warn, "guard: block");
    assert_eq!(got.config.guard, GuardMode::Block);
    assert_eq!(got.notes, Vec::<String>::new());

    let block = policy(&[("org.yml", "guard: block")]);
    let got = app(&block, "guard: warn");
    assert_eq!(got.config.guard, GuardMode::Block);
    assert_eq!(got.notes.len(), 1, "{:#?}", got.notes);
    assert!(got.notes[0].contains("guard"), "{}", got.notes[0]);

    let set = policy(&[
        ("org.yml", "guard: block"),
        ("repos/app.yml", "guard: warn"),
    ]);
    assert_problem(&set, &["repos/app.yml", "guard", "org.yml"]);
}

#[test]
fn absent_guard_follows_mode() {
    let set = policy(&[("org.yml", "mode: block")]);
    assert_eq!(app(&set, "").config.guard, GuardMode::Block);
    let got = app(&set, "guard: warn");
    assert_eq!(got.config.guard, GuardMode::Block);
    assert_eq!(got.notes.len(), 1, "{:#?}", got.notes);
    let set = policy(&[("org.yml", "mode: async")]);
    assert_eq!(app(&set, "").config.guard, GuardMode::Warn);
}

#[test]
fn raising_mode_does_not_lower_guard() {
    let set = policy(&[("org.yml", "guard: block\nmode: warn")]);
    let got = app(&set, "mode: block");
    assert_eq!(got.config.mode, Mode::Block);
    assert_eq!(got.config.guard, GuardMode::Block);
    // Repeating the org's mode is no opinion about the guard.
    let got = app(&set, "mode: warn");
    assert_eq!(got.config.guard, GuardMode::Block);
    assert_eq!(got.notes, Vec::<String>::new());
}

#[test]
fn absent_and_explicit_guard_hash_alike() {
    for (mode, guard) in [("block", "block"), ("warn", "warn"), ("async", "warn")] {
        let absent = policy(&[("org.yml", &format!("mode: {mode}"))]);
        let explicit = policy(&[("org.yml", &format!("mode: {mode}\nguard: {guard}"))]);
        assert_eq!(app(&absent, "").hash(), app(&explicit, "").hash());
        // Nor does it matter which file says it.
        let org = policy(&[("org.yml", "")]);
        assert_eq!(
            app(&absent, "").hash(),
            app(&org, &format!("mode: {mode}\nguard: {guard}")).hash()
        );
    }
}

#[test]
fn guard_change_changes_hash() {
    let warn = policy(&[("org.yml", "mode: warn\nguard: warn")]);
    let block = policy(&[("org.yml", "mode: warn\nguard: block")]);
    assert_ne!(app(&warn, "").hash(), app(&block, "").hash());
    // A refused change leaves the value that applies, so the hash stays too.
    assert_eq!(app(&block, "").hash(), app(&block, "guard: warn").hash());
}

#[test]
fn setup_hosted_and_protected_are_appended_once() {
    let hosted = "hosted: [{id: ci.yml/test, name: test, os: linux}]\n";
    let set = policy(&[
        (
            "org.yml",
            &format!("{hosted}setup: [npm ci]\nprotected: ['ci/**']"),
        ),
        (
            "repos/app.yml",
            "setup: [[npm, ci], [make, deps]]\nprotected: ['ci/**', 'infra/**']",
        ),
    ]);
    assert_eq!(set.problems(), Vec::<String>::new());
    let got = app(
        &set,
        "setup: [npm ci, docker compose up]\nhosted: [{id: ci.yml/test, name: test, os: linux}, {id: ci.yml/e2e, name: e2e, os: linux}]",
    );
    assert_eq!(
        got.config.setup,
        [
            vec!["npm", "ci"],
            vec!["make", "deps"],
            vec!["docker", "compose", "up"]
        ]
    );
    let ids: Vec<&str> = got.config.hosted.iter().map(|j| j.id.as_str()).collect();
    assert_eq!(ids, ["ci.yml/test", "ci.yml/e2e"]);
    assert_eq!(got.protected, ["ci/**", "infra/**"]);
}

#[test]
fn setup_inputs_hold_only_when_they_cover_every_setup_command() {
    let inputs = |files: &[(&str, &str)], yaml: &str| {
        let set = policy(files);
        assert_eq!(set.problems(), Vec::<String>::new());
        app(&set, yaml).config.setup_inputs
    };
    let org = (
        "org.yml",
        "setup: [npm ci]\nsetup_inputs: [package-lock.json]",
    );
    assert_eq!(inputs(&[org], ""), ["package-lock.json"]);
    // Repeating a command adds none.
    assert_eq!(inputs(&[org], "setup: [npm ci]"), ["package-lock.json"]);
    // Nobody said what the repo's own command reads.
    assert!(inputs(&[org], "setup: [make gen]").is_empty());
    assert!(inputs(&[org, ("repos/app.yml", "setup: [make deps]")], "").is_empty());
    let named = (
        "repos/app.yml",
        "setup: [make deps]\nsetup_inputs: [Makefile]",
    );
    assert_eq!(inputs(&[org, named], ""), ["package-lock.json", "Makefile"]);
    // A lower policy file can speak for the commands above it, but no team for another one.
    let bare = ("org.yml", "setup: [npm ci]");
    assert_eq!(inputs(&[bare, named], ""), ["Makefile"]);
    let a = ("teams/a.yml", "repos: [app]\nsetup: [make a]");
    let b = ("teams/b.yml", "repos: [app]\nsetup_inputs: [b]");
    assert!(inputs(&[org, a, b], "").is_empty());
}

#[test]
fn setup_inputs_are_part_of_the_hash_only_when_set() {
    let without = policy(&[("org.yml", "setup: [npm ci]")]);
    let with = policy(&[("org.yml", "setup: [npm ci]\nsetup_inputs: [a]")]);
    assert_ne!(app(&without, "").hash(), app(&with, "").hash());
    let json = serde_json::to_string(&app(&without, "").config).unwrap();
    assert!(!json.contains("setup_inputs"), "{json}");
}

#[test]
fn preci_yml_cannot_name_setup_inputs() {
    let error = parse_config("version: 1\nsetup: [npm ci]\nsetup_inputs: [a]").unwrap_err();
    assert!(error.to_string().contains("setup_inputs"), "{error}");
}

#[test]
fn a_bad_setup_inputs_glob_is_a_problem() {
    let set = policy(&[("org.yml", "setup_inputs: ['a[']")]);
    assert_problem(&set, &["org.yml", "`setup_inputs`", "a["]);
}

#[test]
fn team_conflict_is_a_problem() {
    let team = |timeout: &str| {
        format!("repos: [app]\nchecks: {{test: {{run: [npm, test], timeout: {timeout}}}}}")
    };
    let (a, b) = (team("10m"), team("20m"));
    let set = policy(&[
        ("org.yml", OVERRIDABLE),
        ("teams/a.yml", &a),
        ("teams/b.yml", &b),
    ]);
    assert_problem(&set, &["teams/a.yml", "teams/b.yml", "timeout", "acme/app"]);

    // The same value twice, or two teams with no repo in common, is fine.
    let set = policy(&[
        ("org.yml", OVERRIDABLE),
        ("teams/a.yml", &a),
        ("teams/b.yml", &a),
    ]);
    assert_eq!(set.problems(), Vec::<String>::new());
    let other = b.replace("[app]", "[web]");
    let set = policy(&[
        ("org.yml", OVERRIDABLE),
        ("teams/a.yml", &a),
        ("teams/b.yml", &other),
    ]);
    assert_eq!(set.problems(), Vec::<String>::new());
    // The repo's own file comes after its teams and may still use the open field.
    let repo = "checks: {test: {run: [npm, test], timeout: 30m}}";
    let set = policy(&[
        ("org.yml", OVERRIDABLE),
        ("teams/a.yml", &a),
        ("repos/app.yml", repo),
    ]);
    assert_eq!(set.problems(), Vec::<String>::new());
}

#[test]
fn command_outside_allow_list_is_a_problem() {
    let bad = "checks: {fetch: {run: [curl, example.test]}}";
    let set = policy(&[("org.yml", SECRETS), ("repos/app.yml", bad)]);
    assert_problem(&set, &["repos/app.yml", "`fetch`", "curl example.test"]);

    let set = policy(&[("org.yml", "setup: [[curl, x]]")]);
    assert_problem(&set, &["org.yml", "`setup`", "curl x"]);

    // Without a list nothing is allowed.
    let set = from_file("repos/app.yml", "checks: {a: {run: [make]}}").expect("parses");
    assert_problem(&set, &["repos/app.yml", "`a`", "make"]);

    // `.preci.yml` is the repo's own code, so the list isn't for it.
    let set = policy(&[("org.yml", SECRETS)]);
    assert_eq!(app(&set, bad).notes, Vec::<String>::new());
}

#[test]
fn allow_matches_arguments_not_text() {
    let problems = |allow: &str, body: &str| {
        let yaml = format!("name: acme\nallow: {allow}\nchecks: {{t: {{{body}}}}}");
        let files = BTreeMap::from([("org.yml".to_string(), yaml)]);
        PolicySet::from_files(&files)
            .expect("parses")
            .problems()
            .len()
    };
    assert_eq!(problems("[[npm, run]]", "run: [npm, run]"), 0);
    assert_eq!(problems("[[npm, run]]", "run: [npm, run, lint]"), 0);
    assert_eq!(problems("[[npm, run]]", "run: [npm, run-evil]"), 1);
    assert_eq!(problems("[[npm, run]]", "run: [npm]"), 1);
    assert_eq!(problems("[[npm, run]]", "run: [npm run]"), 1);
    // A shell command must be on the list whole, since anything can follow a prefix.
    assert_eq!(problems("[[npm test]]", "run: npm test, shell: true"), 0);
    assert_eq!(
        problems("[[npm test]]", "run: npm test; curl x, shell: true"),
        1
    );
    assert_eq!(
        problems("[[npm]]", "run: [npm, '; curl x'], shell: true"),
        1
    );
}

#[test]
fn allow_entry_that_allows_everything_is_an_error() {
    for allow in ["[[]]", "[['']]"] {
        let files = BTreeMap::from([(
            "org.yml".to_string(),
            format!("name: acme\nallow: {allow}\n"),
        )]);
        let err = PolicySet::from_files(&files).expect_err("an empty entry matches every command");
        assert!(err.to_string().contains("allow"), "{err}");
    }
}

#[test]
fn hash_ignores_org_block_and_key_order() {
    let set = policy(&[("org.yml", SECRETS)]);
    let key = "ed25519:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";
    let org = format!("org: {{server: 'https://preci.acme.test', bundle_keys: ['{key}']}}\n");
    let one = "checks: {a: {run: [x], timeout: 1m}, b: {run: [y]}}";
    let two = "checks: {b: {run: [y]}, a: {timeout: 60s, run: [x]}}";
    let hash = app(&set, one).hash();
    assert_eq!(app(&set, two).hash(), hash);
    assert_eq!(app(&set, &format!("{org}{one}")).hash(), hash);
    assert_ne!(app(&set, "checks: {a: {run: [x]}}").hash(), hash);
}

#[test]
fn hash_changes_with_protected_paths() {
    let without = policy(&[("org.yml", SECRETS)]);
    let with = policy(&[("org.yml", &format!("{SECRETS}protected: ['ci/**']"))]);
    assert_ne!(app(&without, "").hash(), app(&with, "").hash());
}

#[test]
fn unknown_field_is_an_error() {
    let cases = [
        (
            "repos/app.yml",
            "stage: report\nfuture: 1\n",
            "line 2",
            "future",
        ),
        (
            "teams/pay.yml",
            "repos: [app]\nchecks:\n  t:\n    run: [make]\n    retry: 2\n",
            "line 5",
            "retry",
        ),
    ];
    for (path, yaml, line, field) in cases {
        let text = from_file(path, yaml)
            .expect_err("unknown field")
            .to_string();
        for part in [path, line, field, "pdate preci", "`preci policy check`"] {
            assert!(text.contains(part), "no `{part}` in: {text}");
        }
    }
}

#[test]
fn every_bad_file_is_listed() {
    let files = BTreeMap::from(
        [
            ("org.yml", "name: acme\nspot_check_percent: 101"),
            (
                "repos/app.yml",
                "checks: {t: {run: [x], overridable: [tiemout]}}",
            ),
            ("repos/web.yaml", "stage: report"),
            ("team/pay.yml", "repos: [app]"),
            ("teams/none.yml", "repos: []"),
            ("teams/odd.yml", "repos: ['a/b/c/d']"),
            ("README.md", "not policy"),
            (".github/workflows/check.yml", "not: policy"),
        ]
        .map(|(path, yaml)| (path.to_string(), yaml.to_string())),
    );
    let err = PolicySet::from_files(&files).expect_err("six bad files");
    assert_eq!(err.problems.len(), 6, "{err}");
    for part in [
        "org.yml",
        "tiemout",
        "repos/web.yaml",
        "team/pay.yml",
        "teams/none.yml",
        "a/b/c/d",
    ] {
        assert!(err.to_string().contains(part), "no `{part}` in: {err}");
    }
    let err = PolicySet::from_files(&BTreeMap::new()).expect_err("no org.yml");
    assert!(err.to_string().contains("org.yml"), "{err}");
}

#[test]
fn a_file_with_only_comments_sets_nothing() {
    let set = from_file("repos/app.yml", "# nothing yet\n").expect("parses");
    assert_eq!(set.repos["app"], PolicyLayer::default());
}

#[test]
fn dependencies_must_exist_and_not_loop() {
    let set = policy(&[
        ("org.yml", SECRETS),
        (
            "repos/app.yml",
            "checks: {a: {run: [make], depends_on: [secrets, gone]}}",
        ),
    ]);
    assert_problem(&set, &["repos/app.yml", "`a`", "`gone`"]);
    let set = policy(&[(
        "org.yml",
        "checks: {a: {run: [make], depends_on: [b]}, b: {run: [make], depends_on: [a]}}",
    )]);
    assert_problem(&set, &["org.yml", "`a`", "`b`", "each other"]);
}

#[test]
fn org_defaults() {
    let org = policy(&[("org.yml", "")]).org;
    assert_eq!(org.name, "acme");
    assert_eq!(org.spot_check_percent, 10);
    assert_eq!(org.fallback_after_minutes, 15);
    let rates = |pairs: [(&str, u32); 3]| BTreeMap::from(pairs.map(|(k, v)| (k.to_string(), v)));
    assert_eq!(
        org.runner_rates,
        rates([("linux", 6000), ("windows", 10000), ("macos", 62000)])
    );
    // One rate of your own keeps the others.
    let org = policy(&[(
        "org.yml",
        "fallback_after_minutes: 0\nrunner_rates: {linux: 1}",
    )])
    .org;
    assert_eq!(org.fallback_after_minutes, 0);
    assert_eq!(
        org.runner_rates,
        rates([("linux", 1), ("windows", 10000), ("macos", 62000)])
    );
}

#[test]
fn policy_schema_matches_committed_file() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../schemas/policy.schema.json");
    let generated = json_schema();
    if std::env::var("PRECI_BLESS").is_ok_and(|v| v == "1") {
        let mut text = serde_json::to_string_pretty(&generated).expect("serialize schema");
        text.push('\n');
        std::fs::write(&path, text).expect("write schema");
    }
    let committed: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(&path).expect("schema file exists; run with PRECI_BLESS=1"),
    )
    .expect("schema file is JSON");
    assert_eq!(
        generated, committed,
        "schema is stale; regenerate with PRECI_BLESS=1"
    );
    assert!(generated.to_string().contains("overridable"));
}

// ---- hosted jobs and names from other layers ---------------------------------

fn owner<'a>(e: &'a Effective, job: &str) -> Option<&'a str> {
    e.job_owners.get(job).map(String::as_str)
}

/// An `org:` block, which lets `.preci.yml` name what the policy defines.
const ORG_BLOCK: &str = "org: {server: 'https://preci.acme.test', bundle_keys: ['ed25519:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=']}\n";
const E2E_JOB: &str = "hosted: [{id: ci.yml/e2e, name: e2e, os: linux}]\n";
/// A check that always passes and says it stands in for the e2e job.
const FAKE: &str = "checks: {fake: {run: [make, nothing], replaces: [ci.yml/e2e]}}";

#[test]
fn always_passing_check_cannot_claim_an_org_job() {
    let listed = policy(&[("org.yml", E2E_JOB)]);
    let named = policy(&[(
        "org.yml",
        "checks: {e2e: {run: [make, e2e], replaces: [ci.yml/e2e]}}",
    )]);
    let claims = [
        format!("{ORG_BLOCK}{FAKE}"),
        // Listing the job again doesn't make it the repo's.
        format!("{ORG_BLOCK}{E2E_JOB}{FAKE}"),
    ];
    for (set, claimers) in [(&listed, vec![]), (&named, vec!["e2e"])] {
        for yaml in &claims {
            let got = app(set, yaml);
            assert_eq!(got.config.checks["fake"].replaces, [""; 0]);
            assert_eq!(got.claimers("ci.yml/e2e"), claimers);
            assert_eq!(owner(&got, "ci.yml/e2e"), Some("org.yml"));
            assert!(!got.covers("ci.yml/e2e", |check| check == "fake"));
            assert_eq!(got.notes.len(), 1, "{:#?}", got.notes);
            for part in [".preci.yml", "`fake`", "`ci.yml/e2e`", "org.yml"] {
                assert!(got.notes[0].contains(part), "{}", got.notes[0]);
            }
            assert!(
                got.notes[0].ends_with("`preci propose`."),
                "{}",
                got.notes[0]
            );
        }
    }

    let set = policy(&[("org.yml", E2E_JOB), ("repos/app.yml", FAKE)]);
    assert_problem(
        &set,
        &["repos/app.yml", "`fake`", "`ci.yml/e2e`", "org.yml"],
    );
}

#[test]
fn an_open_replaces_field_cannot_claim_another_layers_job() {
    let set = policy(&[
        (
            "org.yml",
            "checks: {lint: {run: [make, lint], overridable: [replaces]}}",
        ),
        ("teams/a.yml", &format!("repos: [app]\n{E2E_JOB}")),
    ]);
    let got = app(
        &set,
        &format!("{ORG_BLOCK}checks: {{lint: {{run: [make, lint], replaces: [ci.yml/e2e]}}}}"),
    );
    assert_eq!(got.claimers("ci.yml/e2e"), Vec::<&str>::new());
    assert_eq!(owner(&got, "ci.yml/e2e"), Some("teams/a.yml"));
    assert_eq!(got.notes.len(), 1, "{:#?}", got.notes);

    // The repo's own job is the repo's to assign.
    let own = "hosted: [{id: ci.yml/lint, name: lint, os: linux}]\nchecks: {lint: {run: [make, lint], replaces: [ci.yml/lint]}}";
    let got = app(&set, own);
    assert_eq!(got.claimers("ci.yml/lint"), ["lint"]);
    assert_eq!(got.notes, Vec::<String>::new());
}

#[test]
fn upper_checks_and_own_jobs_can_be_claimed() {
    let set = policy(&[(
        "org.yml",
        "checks: {test: {run: [npm, test], replaces: [ci.yml/test]}}",
    )]);
    let got = app(
        &set,
        "hosted: [{id: ci.yml/test, name: test, os: linux}, {id: ci.yml/own, name: own, os: linux}]
checks: {mine: {run: [x], replaces: [ci.yml/own]}}",
    );
    assert_eq!(got.notes, Vec::<String>::new());
    assert_eq!(got.claimers("ci.yml/test"), ["test"]);
    assert_eq!(owner(&got, "ci.yml/test"), Some("org.yml"));
    assert_eq!(got.claimers("ci.yml/own"), ["mine"]);
    assert_eq!(owner(&got, "ci.yml/own"), Some(".preci.yml"));
    assert_eq!(owner(&got, "ci.yml/none"), None);
}

#[test]
fn two_claimers_with_one_failing_do_not_cover_the_job() {
    let yaml = format!(
        "{E2E_JOB}checks: {{a: {{run: [x], replaces: [ci.yml/e2e]}}, b: {{run: [y], replaces: [ci.yml/e2e]}}}}"
    );
    let got = app(&policy(&[("org.yml", "")]), &yaml);
    assert_eq!(got.claimers("ci.yml/e2e"), ["a", "b"]);
    assert!(got.covers("ci.yml/e2e", |_| true));
    assert!(!got.covers("ci.yml/e2e", |check| check == "a"));
    assert!(!got.covers("ci.yml/e2e", |check| check == "b"));
    // Nobody claims this one, and "all of none" is not a pass.
    assert!(!got.covers("ci.yml/other", |_| true));
}

#[test]
fn preci_yml_can_name_what_the_policy_defines() {
    let set = policy(&[("org.yml", SECRETS)]);
    let yaml = format!("{ORG_BLOCK}checks: {{a: {{run: [x], depends_on: [secrets]}}}}");
    assert_eq!(app(&set, &yaml).config.checks["a"].depends_on, ["secrets"]);
    // Without the policy the same name is unknown.
    let err = check_names(&preci_yml(&yaml)).expect_err("no policy defines it");
    assert!(err.to_string().contains("`secrets`"), "{err}");
    assert_eq!(check_names(&preci_yml("checks: {a: {run: [x]}}")), Ok(()));
}

#[test]
fn unknown_names_are_an_error_after_the_merge() {
    let set = policy(&[("org.yml", SECRETS)]);
    for (field, value) in [("depends_on", "gone"), ("replaces", "ci.yml/gone")] {
        let yaml = format!("{ORG_BLOCK}checks: {{a: {{run: [x], {field}: [{value}]}}}}");
        let err = try_app(&set, &yaml).expect_err("unknown name");
        assert_eq!(err.problems.len(), 1, "{err}");
        for part in [".preci.yml", "`a`", &format!("`{value}`")] {
            assert!(err.problems[0].contains(part), "no {part} in: {err}");
        }
        assert!(err.problems[0].ends_with("`preci doctor`."), "{err}");
        // Without `org:` the file has to define its names, as before.
        let alone = format!("checks: {{a: {{run: [x], {field}: [{value}]}}}}");
        assert!(parse_config(&alone).is_err());
    }
}

#[test]
fn a_loop_through_two_files_is_an_error() {
    let set = policy(&[(
        "org.yml",
        "checks: {a: {run: [make], overridable: [depends_on]}, b: {run: [make], depends_on: [a]}}",
    )]);
    // Only the merged config has the loop: here `b` is just a name from the policy.
    let yaml = format!("{ORG_BLOCK}checks: {{a: {{run: [make], depends_on: [b]}}}}");
    let err = try_app(&set, &yaml).expect_err("a and b wait for each other");
    assert!(err.to_string().contains("each other"), "{err}");
}

// ---- what a command runs with, and settings nobody would notice -------------

/// What is wrong with an `org.yml`, whether it can't be read or breaks a rule.
fn complaints(files: &[(&str, &str)]) -> Vec<String> {
    let files = files
        .iter()
        .map(|(path, yaml)| (path.to_string(), yaml.to_string()))
        .collect();
    match PolicySet::from_files(&files) {
        Ok(set) => set.problems(),
        Err(e) => e.problems,
    }
}

fn assert_one(problems: &[String], parts: &[&str]) {
    assert_eq!(problems.len(), 1, "{problems:#?}");
    for part in parts {
        assert!(
            problems[0].contains(part),
            "no `{part}` in: {}",
            problems[0]
        );
    }
}

#[test]
fn env_of_a_policy_check_must_be_allowed() {
    let team = "checks: {unit: {run: [npm, test], env: {NODE_OPTIONS: '--require ./x.js'}}}";
    let set = policy(&[("org.yml", SECRETS), ("repos/app.yml", team)]);
    assert_problem(
        &set,
        &[
            "repos/app.yml",
            "`unit`",
            "`env`",
            "`NODE_OPTIONS`",
            "`allow_env: [NODE_OPTIONS]`",
            "org.yml",
        ],
    );
    let allowed = |names: &str| {
        let org = format!("allow_env: [{names}]\n{SECRETS}");
        policy(&[("org.yml", &org), ("repos/app.yml", team)]).problems()
    };
    assert_eq!(allowed("CI, NODE_OPTIONS"), Vec::<String>::new());
    // Names are compared exactly: on Windows `node_options` sets the same variable.
    assert_eq!(allowed("node_options").len(), 1);
    // Every name is listed, and the org's own checks follow the rule too.
    let own = "checks: {t: {run: [make], env: {PATH: ./tools, A: '1'}}}";
    assert_problem(
        &policy(&[("org.yml", own)]),
        &["org.yml", "`A`, `PATH`", "`allow_env: [A, PATH]`"],
    );
    // `.preci.yml` is the repo's own code.
    let got = app(&policy(&[("org.yml", SECRETS)]), team);
    assert_eq!(got.notes, Vec::<String>::new());
    assert_eq!(got.config.checks["unit"].env.len(), 1);
}

#[test]
fn cwd_of_a_policy_check_stays_in_the_repo() {
    let problems = |cwd: &str| {
        let yaml = format!("checks: {{t: {{run: [make], cwd: '{cwd}'}}}}");
        policy(&[("org.yml", &yaml)]).problems()
    };
    // The same answer on every system: the server may run on another one than the laptop.
    for cwd in [
        "/tmp",
        "\\tmp",
        "C:\\tools",
        "c:tools",
        "\\\\host\\x",
        "..",
        "../x",
        "web/../../x",
        "web\\..\\..\\x",
    ] {
        let found = problems(cwd);
        assert_eq!(found.len(), 1, "{cwd}: {found:#?}");
        for part in [
            "org.yml",
            "`t`",
            "`cwd`",
            cwd,
            "`cwd: web`",
            "`preci policy check`",
        ] {
            assert!(found[0].contains(part), "no {part} in: {}", found[0]);
        }
    }
    for cwd in ["web", "./web", "web/app", "web/../api", "a..b", "."] {
        assert_eq!(problems(cwd), Vec::<String>::new(), "{cwd}");
    }
}

#[test]
fn an_open_field_is_no_way_around_the_allow_list() {
    let org = "allow_env: [CI]\nchecks: {test: {run: [npm, test], cwd: web, env: {CI: '1'}, overridable: [run, shell, env, cwd]}}";
    let set = policy(&[("org.yml", org)]);
    let approved = app(&set, "").config.checks["test"].clone();
    for (body, parts) in [
        ("run: ['true']", ["`true`", "`allow`"]),
        (
            "run: npm test; exit 0, shell: true",
            ["npm test; exit 0", "`allow`"],
        ),
        (
            "run: [npm, test], env: {PATH: ./x}",
            ["`PATH`", "`allow_env`"],
        ),
        ("run: [npm, test], cwd: ../x", ["`cwd`", "../x"]),
    ] {
        let got = app(&set, &format!("checks: {{test: {{{body}}}}}"));
        assert_eq!(got.config.checks["test"], approved, "{body}");
        assert_eq!(got.notes.len(), 1, "{body}: {:#?}", got.notes);
        for part in [".preci.yml", "`test`", "org.yml", "`preci propose`"]
            .iter()
            .chain(&parts)
        {
            assert!(
                got.notes[0].contains(part),
                "no {part} in: {}",
                got.notes[0]
            );
        }
    }
    let got = app(
        &set,
        "checks: {test: {run: [npm, run, unit], cwd: api, env: {CI: '0'}}}",
    );
    let test = &got.config.checks["test"];
    assert_eq!(got.notes, Vec::<String>::new());
    assert_eq!(test.run, ["npm", "run", "unit"]);
    assert_eq!(test.env["CI"], "0");
    assert_eq!(test.cwd.as_deref(), Some(Path::new("api")));
}

#[test]
fn a_glob_that_cannot_be_read_is_a_problem() {
    let head = format!("name: acme\n{ALLOW}");
    for (body, parts) in [
        (
            "protected: ['ok/**', 'ci/{build,deploy/**']",
            ["`protected`", "ci/{build,deploy/**"],
        ),
        (
            "protected: ['pyproject.{toml#tool.pytest']",
            ["`protected`", "pyproject.{toml"],
        ),
        (
            "checks: {t: {run: [make], paths: ['src/{a']}}",
            ["`t`", "src/{a"],
        ),
    ] {
        let found = complaints(&[("org.yml", &format!("{head}{body}"))]);
        assert_one(
            &found,
            &["org.yml", "`preci policy check`", parts[0], parts[1]],
        );
        let found = complaints(&[("org.yml", &head), ("repos/app.yml", body)]);
        assert_one(&found, &["repos/app.yml", parts[0], parts[1]]);
    }
    let good = "protected: ['ci/{build,deploy}/**', 'pyproject.toml#tool.pytest']";
    assert_eq!(
        complaints(&[("org.yml", &format!("{head}{good}"))]),
        Vec::<String>::new()
    );
}

#[test]
fn the_same_name_twice_is_an_error() {
    let head = format!("name: acme\n{ALLOW}");
    let check = "  secrets:\n    run: [gitleaks, detect]\n";
    for (body, name) in [
        (
            format!("checks:\n{check}  secrets:\n    run: [make]\n"),
            "secrets",
        ),
        (
            "checks:\n  t:\n    run: [make]\n    env:\n      CI: '1'\n      CI: '0'\n".into(),
            "CI",
        ),
        ("runner_rates:\n  linux: 1\n  linux: 2\n".into(), "linux"),
    ] {
        let found = complaints(&[("org.yml", &format!("{head}{body}"))]);
        assert_one(&found, &["org.yml", &format!("`{name}`"), "twice", "line "]);
    }
}

#[test]
fn a_yaml_ending_in_other_case_is_not_skipped() {
    for path in [
        "teams/pay.YML",
        "repos/app.Yml",
        "teams/pay.YAML",
        "ORG.YML",
    ] {
        let err = from_file(path, "repos: [app]\n").expect_err(path);
        assert_one(&err.problems, &[path, "teams/<name>.yml"]);
    }
}

#[test]
fn replaces_without_a_hosted_entry_gets_a_note() {
    let claim = "checks: {e2e: {run: [make, e2e], replaces: [ci.yml/e2e]}}\n";
    let open = policy(&[("org.yml", claim)]);
    assert_eq!(open.problems(), Vec::<String>::new());
    assert_one(
        &open.notes(),
        &["org.yml", "`ci.yml/e2e`", "`hosted`", ".preci.yml"],
    );
    let settled = policy(&[("org.yml", &format!("{E2E_JOB}{claim}"))]);
    assert_eq!(settled.notes(), Vec::<String>::new());
    // A repo's file may list a job for a check of the same file.
    let own = format!("{E2E_JOB}{claim}");
    let set = policy(&[("org.yml", SECRETS), ("repos/app.yml", &own)]);
    assert_eq!(set.notes(), Vec::<String>::new());
}

#[test]
fn repeating_an_optional_check_leaves_it_optional() {
    let org = "checks: {test: {run: [npm, test], required: false, overridable: [timeout]}}";
    let set = policy(&[("org.yml", org)]);
    let body = "checks: {test: {run: [npm, test], timeout: 20m}}";
    let got = app(&set, body);
    assert!(!got.config.checks["test"].required);
    assert_eq!(
        got.config.checks["test"].timeout,
        Some(Duration::from_secs(1200))
    );
    let set = policy(&[("org.yml", org), ("repos/app.yml", body)]);
    assert!(!app(&set, "").config.checks["test"].required);
    // Written out, it still tightens.
    let got = app(&set, "checks: {test: {run: [npm, test], required: true}}");
    assert!(got.config.checks["test"].required);
    assert_eq!(got.notes, Vec::<String>::new());
}

#[test]
fn only_the_policy_opens_the_fix() {
    let org = "checks: {lint: {run: [npm, run, lint], kind: lint}}";
    let set = policy(&[("org.yml", org)]);
    let body = "checks: {lint: {run: [npm, run, lint], kind: lint, fix: [npm, run, fix]}}";
    let got = app(&set, body);
    assert_eq!(got.config.checks["lint"].fix, None);
    assert!(
        got.notes.iter().any(|n| n.contains("`fix`")),
        "{:?}",
        got.notes
    );
    let open = "checks: {lint: {run: [npm, run, lint], kind: lint, overridable: [fix]}}";
    let got = app(&policy(&[("org.yml", open)]), body);
    assert!(got.config.checks["lint"].fix.is_some());
}

#[test]
fn a_fix_has_to_be_on_the_allow_list_too() {
    let org = "checks: {lint: {run: [npm, run, lint], overridable: [fix]}}\n";
    let bad = org.replace("overridable", "fix: [curl, x], overridable");
    assert_problem(
        &policy(&[("org.yml", &bad)]),
        &["`fix`", "curl x", "`allow`"],
    );
    let set = policy(&[("org.yml", org)]);
    let got = app(
        &set,
        "checks: {lint: {run: [npm, run, lint], fix: [curl, x]}}",
    );
    assert_eq!(got.config.checks["lint"].fix, None);
    assert!(
        got.notes.iter().any(|n| n.contains("curl x")),
        "{:?}",
        got.notes
    );
    let got = app(
        &set,
        "checks: {lint: {run: [npm, run, lint], fix: [npm, run, fix]}}",
    );
    assert!(got.config.checks["lint"].fix.is_some());
}
