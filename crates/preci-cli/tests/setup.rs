//! Guided setup, `preci init` and `preci doctor`, through the real binary. Everything is
//! pointed at a throwaway config dir (`PRECI_CONFIG_DIR`) and home (`PRECI_HOME`).

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use preci_cli::cmd::setup::{Detection, render_screen, screen_defaults};
use preci_core::config::{Where, parse_config};
use preci_testkit::{FixtureRepo, fixture};

const AGENT_ENV: [&str; 5] = [
    "CLAUDECODE",
    "CODEX_SANDBOX",
    "CURSOR_AGENT",
    "COPILOT_AGENT",
    "PRECI_HUMAN",
];

struct Env {
    cfg: tempfile::TempDir,
    home: tempfile::TempDir,
    /// A stand-in `claude` first on PATH, so no test ever talks to a real Claude Code.
    bin: tempfile::TempDir,
}

impl Env {
    fn new() -> Env {
        let bin = tempfile::tempdir().unwrap();
        stub_claude(bin.path());
        Env {
            cfg: tempfile::tempdir().unwrap(),
            home: tempfile::tempdir().unwrap(),
            bin,
        }
    }

    fn preci(&self, dir: &Path, args: &[&str]) -> std::process::Output {
        self.cmd(dir, args).output().unwrap()
    }

    fn cmd(&self, dir: &Path, args: &[&str]) -> Command {
        let exe = preci_testkit::preci_exe();
        let mut cmd = preci_testkit::sandboxed(&exe);
        cmd.args(args)
            .current_dir(dir)
            .env("PRECI_CONFIG_DIR", self.cfg.path())
            .env("PRECI_HOME", self.home.path())
            .env("CODEX_HOME", self.home.path().join(".codex"))
            .env("COPILOT_HOME", self.home.path().join(".copilot"))
            .env("NO_COLOR", "1")
            // Never this machine's own Claude Code settings.
            .env_remove("CLAUDE_CONFIG_DIR")
            .env("PATH", path_with(&[self.bin.path(), exe.parent().unwrap()]));
        for v in AGENT_ENV {
            cmd.env_remove(v);
        }
        cmd
    }

    fn claude_settings(&self) -> PathBuf {
        self.home.path().join(".claude").join("settings.json")
    }
}

/// PATH with `dirs` in front: the stub `claude`, and the folder of the `preci` binary (so it is
/// "on the PATH").
fn path_with(dirs: &[&Path]) -> std::ffi::OsString {
    let mut paths: Vec<PathBuf> = dirs.iter().map(|d| d.to_path_buf()).collect();
    paths.extend(std::env::split_paths(
        &std::env::var_os("PATH").unwrap_or_default(),
    ));
    std::env::join_paths(paths).unwrap()
}

fn stub_claude(dir: &Path) {
    #[cfg(windows)]
    fs::write(
        dir.join("claude.cmd"),
        "@echo off\r\necho %* >> \"%~dp0claude-calls.txt\"\r\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        let path = dir.join("claude");
        preci_testkit::write_program(
            &path,
            "#!/bin/sh\necho \"$@\" >> \"$(dirname \"$0\")/claude-calls.txt\"\n",
        );
    }
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

fn repo() -> FixtureRepo {
    fixture("node-vitest")
}

// ---- guided setup -----------------------------------------------------------------------

#[test]
fn noninteractive_prints_commands() {
    let env = Env::new();
    let fx = repo();
    let out = env.preci(fx.dir.path(), &[]);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let stdout = text(&out.stdout);
    assert!(stdout.contains("preci add claude"), "{stdout}");
    assert!(stdout.contains("preci add mcp"), "{stdout}");
    assert!(stdout.contains("Already on: guard"), "{stdout}");
    assert!(
        stdout.contains("Found: Node project · 3 checks (lint, typecheck, test)"),
        "{stdout}"
    );
    // The plan changes nothing.
    assert!(!env.claude_settings().exists());
    assert!(!env.cfg.path().join("preci").join("installed.json").exists());
}

#[test]
fn an_agent_environment_never_opens_the_menu() {
    let env = Env::new();
    let fx = repo();
    let mut cmd = env.cmd(fx.dir.path(), &[]);
    cmd.env("CLAUDECODE", "1");
    let out = cmd.output().unwrap();
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert!(text(&out.stdout).contains("preci add claude"));
}

fn detection() -> Detection {
    Detection {
        in_repo: true,
        project: Some("Node"),
        checks: vec!["lint".into(), "typecheck".into(), "test".into()],
        hosted_only: vec![],
        found: vec![],
        claude: true,
        codex: false,
        copilot: false,
        cursor: false,
        others: vec![],
    }
}

#[test]
fn setup_screen_snapshot() {
    let d = detection();
    let screen = render_screen(&d, &screen_defaults(&d, &[]));
    insta::assert_snapshot!(screen, @"
    preci — checks your code before CI does

    Found: Node project · 3 checks (lint, typecheck, test) · Claude Code installed

    What should preci set up?  (space to toggle, enter to confirm)
     [x] Claude Code   run checks when Claude pushes or opens a PR
     [x] Search tools  let agents search full logs instead of reading them
     [x] Test guard    warn when tests are skipped or deleted
     [ ] Codex         same, for Codex
     [x] Git hook      run checks on every git push (humans too)
     [ ] Signoff       show reviewers on GitHub that the checks passed
     [ ] Copilot CLI   same, for Copilot CLI (beta)
     [ ] Cursor        same, for Cursor (beta)
     [ ] CI failures   a short digest of a failed GitHub Actions run, through gh
     [ ] Savings       count what preci stopped and skipped, on this computer only
     [ ] Fixes         repair what a formatter or linter found, with a way back
     [ ] Safe builds   keep Claude's own builds and tests from filling the memory

    ✓ Done. Try it: ask Claude to push a change — or run `preci run` now.
    Undo anything with `preci remove <part>`.
    ");
}

#[test]
fn status_and_setup_list_new_agents() {
    let env = Env::new();
    let fx = repo();
    let dir = fx.dir.path();
    for part in ["copilot", "cursor"] {
        let add = env.preci(dir, &["add", part]);
        assert!(add.status.success(), "{add:?} {}", text(&add.stderr));
    }

    let status = text(&env.preci(dir, &["status"]).stdout);
    assert!(status.contains("copilot: "), "{status}");
    assert!(status.contains("cursor (beta): "), "{status}");
    let json: serde_json::Value =
        serde_json::from_slice(&env.preci(dir, &["status", "--json"]).stdout).unwrap();
    assert_eq!(json["problems"], serde_json::json!([]), "{json}");

    let setup = text(&env.preci(dir, &[]).stdout);
    let on = setup.lines().find(|l| l.starts_with("Already on: "));
    let on = on.unwrap_or_else(|| panic!("{setup}"));
    for part in ["copilot", "cursor"] {
        assert!(on.contains(part), "{on}");
        assert!(!setup.contains(&format!("preci add {part}")), "{setup}");
    }

    // An entry that is gone is reported with the command that repairs it.
    fs::remove_file(env.home.path().join(".cursor").join("hooks.json")).unwrap();
    let broken = text(&env.preci(dir, &["status"]).stdout);
    assert!(
        broken.contains("preci add cursor") || broken.contains("preci doctor"),
        "{broken}"
    );

    for part in ["copilot", "cursor"] {
        let out = env.preci(dir, &["remove", part]);
        assert!(out.status.success(), "{out:?} {}", text(&out.stderr));
    }
    assert!(!env.home.path().join(".copilot/hooks/preci.json").exists());
    assert!(!env.home.path().join(".cursor/mcp.json").exists());
}

// ---- init -------------------------------------------------------------------------------

#[test]
fn init_yes_writes_yml() {
    let env = Env::new();
    let fx = repo();
    let out = env.preci(fx.dir.path(), &["init", "--yes"]);
    assert_eq!(out.status.code(), Some(0), "{out:?} {}", text(&out.stderr));
    let stdout = text(&out.stdout);
    for name in ["lint", "typecheck", "test"] {
        assert!(stdout.contains(name), "table lists {name}: {stdout}");
    }
    assert!(stdout.contains("package.json"), "source column: {stdout}");

    let written = fs::read_to_string(fx.dir.path().join(".preci.yml")).unwrap();
    let config = parse_config(&written).unwrap_or_else(|e| panic!("{e}\n{written}"));
    assert_eq!(config.checks.len(), 3, "{written}");
    assert!(config.checks.contains_key("lint"));
    assert!(config.checks.contains_key("typecheck"));
    assert!(config.checks.contains_key("test"));

    // What `resolve_config` and `discover` read back is what was shown.
    let repo = preci_core::git::Repo::discover(fx.dir.path())
        .unwrap()
        .unwrap();
    let found = preci_discover::discover(&repo).unwrap();
    assert_eq!(found.len(), 3);
    for c in found {
        assert_eq!(c.def, config.checks[&c.name], "{}", c.name);
    }
}

/// The commands are only looked at here. None of them is ever run.
#[test]
fn init_lists_what_does_not_run_on_this_computer() {
    let env = Env::new();
    let fx = fixture("empty");
    fx.write(
        ".github/workflows/ci.yml",
        r#"name: ci
on: push
jobs:
  test:
    steps:
      - uses: actions/checkout@v4
      - run: git config --global core.autocrlf false
      - name: Format
        if: ${{ !cancelled() }}
        run: cargo fmt --all --check
      - name: Test
        env:
          DATABASE_URL: ${{ matrix.database }}
        run: cargo test --workspace --all-features --no-fail-fast --locked --color always -- --include-ignored
      - name: Python
        run: |
          python -m pip install -r requirements.txt
          python -m pytest -q
      - name: Containers
        run: |
          docker compose up --detach
          ./scripts/wait.sh
      - uses: codecov/codecov-action@v5
      - if: failure()
        run: cat log.txt
  release:
    needs: test
    steps:
      - run: npm ci
      - run: npm publish
"#,
    );
    let out = env.preci(fx.dir.path(), &["init", "--yes"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    let shown = text(&out.stdout).replace("\r\n", "\n");
    for line in shown.lines().filter(|l| l.starts_with("  ")) {
        assert!(line.chars().count() <= 100, "{line}");
    }
    insta::assert_snapshot!("init_output", shown);
    let written = fs::read_to_string(fx.dir.path().join(".preci.yml")).unwrap();
    insta::assert_snapshot!("init_preci_yml", written);
}

#[test]
fn setup_counts_what_runs_here_and_the_rest_apart() {
    let env = Env::new();
    let fx = fixture("empty");
    fx.write(
        ".github/workflows/ci.yml",
        "on: push\njobs:\n  j:\n    steps:\n      - run: npm publish\n      - run: npm test\n      - run: npm run test:prod\n",
    );
    fx.write("package.json", r#"{"scripts":{"test":"jest"}}"#);
    let shown = text(&env.preci(fx.dir.path(), &["setup"]).stdout);
    assert!(
        shown.contains("1 check (j/npm-test), 1 more only in hosted CI"),
        "{shown}"
    );
    let shown = text(&env.preci(fx.dir.path(), &["setup", "--agent"]).stdout);
    let found = &serde_json::from_str::<serde_json::Value>(&shown).unwrap()["found"];
    assert_eq!(found["checks"], serde_json::json!(["j/npm-test"]));
    assert_eq!(
        found["only_in_hosted_ci"],
        serde_json::json!(["j/npm-run-test-prod"])
    );
}

/// A repo with many workflow steps: a short list on the screen, and only checks in the file.
#[test]
fn many_steps_make_a_short_list_and_a_short_file() {
    let env = Env::new();
    let fx = fixture("empty");
    let mut text = String::from("on: push\njobs:\n  a:\n    steps:\n      - run: npm test\n");
    for i in 0..20 {
        text.push_str(&format!("      - run: npm publish p{i}\n"));
        text.push_str(&format!("      - run: pip install p{i} && pytest t{i}\n"));
        text.push_str(&format!("      - run: npm run test:prod-{i}\n"));
        text.push_str(&format!("      - run: git config --global a.b{i} c\n"));
    }
    text.push_str("      - uses: slackapi/slack-github-action@v2\n");
    fx.write(".github/workflows/ci.yml", &text);
    fx.write("package.json", r#"{"scripts":{"test":"jest"}}"#);
    let out = env.preci(fx.dir.path(), &["init", "--yes"]);
    assert_eq!(out.status.code(), Some(0), "{}", text_of(&out));
    let shown = text_of(&out);
    assert!(
        shown.contains("20 steps publish, deploy or send something"),
        "{shown}"
    );
    assert!(
        shown.contains("20 steps change settings of the computer"),
        "{shown}"
    );
    assert!(
        shown.contains("1 step is an action, which only GitHub can run"),
        "{shown}"
    );
    assert!(shown.contains("more"), "{shown}");
    let (_, rest) = shown.split_once("Only hosted CI runs these").unwrap();
    let (rest, saved) = rest.split_once("✓").unwrap();
    assert!(
        rest.lines().count() <= 26,
        "{} lines: {shown}",
        rest.lines().count()
    );
    assert!(saved.contains("1 check") && saved.contains("40"), "{saved}");
    let written = fs::read_to_string(fx.dir.path().join(".preci.yml")).unwrap();
    let config = parse_config(&written).unwrap();
    // One of them runs here. The others are one entry.
    assert_eq!(config.checks.len(), 2, "{written}");
    assert!(written.contains("40 steps that only hosted CI runs"));
    assert!(written.lines().count() < 30, "{written}");
    assert!(!written.contains("npm publish") && !written.contains("git config"));
    // What a person could pick is named in the file, too.
    assert!(written.contains("pytest t0 "), "{written}");
    // It counts the entries of the file.
    let setup = text_of(&env.preci(fx.dir.path(), &["setup"]));
    assert!(
        setup.contains("1 check (a/npm-test), 1 more only in hosted CI"),
        "{setup}"
    );
}

fn text_of(out: &std::process::Output) -> String {
    text(&out.stdout).replace("\r\n", "\n") + &text(&out.stderr)
}

#[test]
fn a_file_without_a_check_still_reads_back() {
    let env = Env::new();
    let fx = fixture("empty");
    fx.write(
        ".github/workflows/ci.yml",
        "on: push\njobs:\n  j:\n    steps:\n      - run: npm publish\n",
    );
    let out = env.preci(fx.dir.path(), &["init", "--yes"]);
    assert_eq!(out.status.code(), Some(0), "{}", text_of(&out));
    let written = fs::read_to_string(fx.dir.path().join(".preci.yml")).unwrap();
    assert!(
        parse_config(&written).unwrap().checks.is_empty(),
        "{written}"
    );
}

#[test]
fn init_says_first_that_nothing_would_run_here() {
    let env = Env::new();
    let fx = fixture("empty");
    fx.write(
        ".github/workflows/ci.yml",
        "on: push\njobs:\n  j:\n    steps:\n      - run: npm publish\n      - run: ./run.sh\n",
    );
    let out = env.preci(fx.dir.path(), &["init", "--yes"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    insta::assert_snapshot!("init_nothing_here", text(&out.stdout).replace("\r\n", "\n"));
}

#[test]
fn init_matches_the_json_schema_keys() {
    let env = Env::new();
    let fx = repo();
    assert!(
        env.preci(fx.dir.path(), &["init", "--yes"])
            .status
            .success()
    );
    let written = fs::read_to_string(fx.dir.path().join(".preci.yml")).unwrap();
    let doc: serde_json::Value = serde_norway::from_str(&written).unwrap();
    let schema: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../schemas/preci.schema.json"),
        )
        .unwrap(),
    )
    .unwrap();
    let top = schema["properties"].as_object().unwrap();
    for key in doc.as_object().unwrap().keys() {
        assert!(top.contains_key(key), "top-level `{key}` is in the schema");
    }
    let check = &schema["$defs"]["RawCheck"];
    let props = check["properties"].as_object().unwrap();
    for (name, def) in doc["checks"].as_object().unwrap() {
        assert!(def.get("run").is_some(), "{name} has run");
        for key in def.as_object().unwrap().keys() {
            assert!(props.contains_key(key), "{name}.{key} is in the schema");
        }
    }
}

#[test]
fn init_refuses_to_overwrite_without_force() {
    let env = Env::new();
    let fx = repo();
    fx.write(
        ".preci.yml",
        "version: 1\nchecks:\n  mine:\n    run: [\"true\"]\n",
    );
    let out = env.preci(fx.dir.path(), &["init", "--yes"]);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let err = text(&out.stderr);
    assert!(
        err.contains(".preci.yml") && err.contains("--force"),
        "{err}"
    );
    assert!(
        err.trim_end()
            .lines()
            .last()
            .unwrap()
            .contains("`preci init --force`"),
        "ends with the command: {err}"
    );
    assert!(
        fs::read_to_string(fx.dir.path().join(".preci.yml"))
            .unwrap()
            .contains("mine"),
        "the file is untouched"
    );

    let forced = env.preci(fx.dir.path(), &["init", "--yes", "--force"]);
    assert_eq!(forced.status.code(), Some(0), "{forced:?}");
    let config =
        parse_config(&fs::read_to_string(fx.dir.path().join(".preci.yml")).unwrap()).unwrap();
    assert_eq!(config.checks.len(), 3, "replaced with the detected checks");
}

#[test]
fn init_without_a_terminal_shows_the_table_and_the_command_to_save() {
    let env = Env::new();
    let fx = repo();
    let out = env.preci(fx.dir.path(), &["init"]);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let stdout = text(&out.stdout);
    assert!(
        stdout.contains("lint") && stdout.contains("typecheck"),
        "{stdout}"
    );
    assert!(stdout.contains("`preci init --yes`"), "{stdout}");
    assert!(!fx.dir.path().join(".preci.yml").exists());
}

#[test]
fn init_outside_a_repo_says_what_to_do() {
    let env = Env::new();
    let dir = tempfile::tempdir().unwrap();
    let out = env.preci(dir.path(), &["init", "--yes"]);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(text(&out.stderr).contains("`git init`"), "{out:?}");
}

/// `NAME@MARK` of the offer, as `preci init` shows it for this text.
fn as_shown(said: &str, name: &str) -> String {
    let start = format!("{name}@");
    let word = said.split([' ', '`', '\n']).find(|w| w.starts_with(&start));
    word.unwrap_or_else(|| panic!("{name} is not offered: {said}"))
        .to_string()
}

/// A test that needs a database on hosted CI is offered, and runs only when somebody picks it.
#[test]
fn a_check_runs_here_when_a_person_picks_it() {
    let env = Env::new();
    let fx = fixture("empty");
    let dir = fx.dir.path();
    fx.write(
        ".github/workflows/ci.yml",
        "on: push\njobs:\n  j:\n    services: { db: { image: 'postgres:16' } }\n    steps:\n      - run: npm run lint\n      - run: npm test\n",
    );
    let file = || fs::read_to_string(dir.join(".preci.yml")).unwrap();
    let here = |name: &str| {
        let config = parse_config(&file()).unwrap();
        config.checks.get(name).map(|c| c.r#where) == Some(Where::Local)
    };
    let shown = text_of(&env.preci(dir, &["init", "--yes"]));
    assert!(
        shown.contains("preci init --yes --pick j/npm-test"),
        "{shown}"
    );
    assert!(!here("j/npm-test"), "{}", file());
    let shown = as_shown(&shown, "j/npm-test");

    // A name alone doesn't say which text the person read.
    let bare = env.preci(dir, &["init", "--yes", "--pick", "j/npm-test"]);
    let said = text_of(&bare);
    assert_eq!(bare.status.code(), Some(1), "{said}");
    assert!(
        said.contains(&format!("preci init --yes --pick {shown}")),
        "{said}"
    );
    assert!(!here("j/npm-test"), "{}", file());

    let wrong = env.preci(dir, &["init", "--yes", "--pick", "nope"]);
    assert_eq!(wrong.status.code(), Some(1));
    assert!(
        text_of(&wrong).contains("--pick j/npm-test"),
        "{}",
        text_of(&wrong)
    );

    // What somebody wrote into the file stays.
    let own = format!("# Ours\n{}", file());
    fx.write(".preci.yml", &own);
    let out = env.preci(dir, &["init", "--yes", "--pick", &shown]);
    assert_eq!(out.status.code(), Some(0), "{}", text_of(&out));
    assert!(here("j/npm-test"), "{}", file());
    assert!(file().starts_with("# Ours\n"), "{}", file());

    fs::remove_file(dir.join(".preci.yml")).unwrap();
    let out = env.preci(dir, &["init", "--yes", "--pick", &shown]);
    assert_eq!(out.status.code(), Some(0), "{}", text_of(&out));
    assert!(here("j/npm-test"), "{}", file());
}

/// A workflow of which preci can run nothing, so that it looks at the scripts of the repo.
const ONLY_AN_ACTION: &str =
    "on: push\njobs:\n  j:\n    steps:\n      - uses: acme/test-everything@v1\n";

/// Nobody makes each push deploy with one word, not even by picking the check.
#[test]
fn a_script_that_does_harm_cannot_be_picked() {
    let env = Env::new();
    let fx = fixture("empty");
    let dir = fx.dir.path();
    fx.write(".github/workflows/ci.yml", ONLY_AN_ACTION);
    fx.write(
        "package.json",
        r#"{"scripts":{"lint":"eslint .","test":"docker compose up -d && jest && vercel deploy --prod && prisma migrate reset --force"}}"#,
    );
    let out = env.preci(dir, &["init", "--yes", "--pick", "test"]);
    let said = text_of(&out);
    assert_eq!(out.status.code(), Some(1), "{said}");
    assert!(!dir.join(".preci.yml").exists(), "{said}");
    // Which part it is, why, and what a person can still do.
    for part in [
        "vercel deploy --prod",
        "publishes, deploys or sends something",
        ".preci.yml",
        "run: [\"npm\",\"test\"]",
    ] {
        assert!(said.contains(part), "{part} is missing: {said}");
    }

    let out = env.preci(dir, &["init", "--yes"]);
    let said = text_of(&out);
    assert_eq!(out.status.code(), Some(0), "{said}");
    let (_, rest) = said.split_once("These stay out").expect(&said);
    assert!(rest.contains("vercel deploy --prod"), "{said}");
    assert!(!said.contains("--pick test"), "{said}");
    let written = fs::read_to_string(dir.join(".preci.yml")).unwrap();
    let config = parse_config(&written).unwrap();
    let runs = |c: &preci_core::config::CheckDef| {
        c.r#where == preci_core::config::Where::Local && c.run.join(" ").contains("test")
    };
    assert!(!config.checks.values().any(runs), "{written}");

    // The same with a file that is there already.
    let out = env.preci(dir, &["init", "--yes", "--pick", "test"]);
    assert_eq!(out.status.code(), Some(1), "{}", text_of(&out));
    let after = fs::read_to_string(dir.join(".preci.yml")).unwrap();
    assert_eq!(after, written);
}

/// Whoever picks a check sees what its scripts do.
#[test]
fn what_can_be_picked_is_shown_with_its_script() {
    let env = Env::new();
    let fx = fixture("empty");
    fx.write(".github/workflows/ci.yml", ONLY_AN_ACTION);
    fx.write(
        "package.json",
        r#"{"scripts":{"test":"acme-prepare && jest"}}"#,
    );
    let said = text_of(&env.preci(fx.dir.path(), &["init", "--yes"]));
    assert!(said.contains("--pick test"), "{said}");
    assert!(said.contains("test: acme-prepare && jest"), "{said}");
}

#[test]
fn picking_a_check_that_runs_already_says_so() {
    let env = Env::new();
    let fx = fixture("empty");
    let dir = fx.dir.path();
    fx.write("package.json", r#"{"scripts":{"test":"jest"}}"#);
    let out = env.preci(dir, &["init", "--yes", "--pick", "test"]);
    let said = text_of(&out);
    assert_eq!(out.status.code(), Some(0), "{said}");
    assert!(said.contains("`test` runs here already"), "{said}");
    let out = env.preci(dir, &["init", "--yes", "--pick", "test"]);
    let said = text_of(&out);
    assert_eq!(out.status.code(), Some(0), "{said}");
    assert!(said.contains("`test` runs here already"), "{said}");
}

/// A pick changes where a check runs. The rest of the entry is the person's.
#[test]
fn a_pick_keeps_what_a_person_wrote_into_the_entry() {
    let env = Env::new();
    let fx = fixture("empty");
    let dir = fx.dir.path();
    fx.write(
        ".github/workflows/ci.yml",
        "on: push\njobs:\n  j:\n    services: { db: { image: 'postgres:16' } }\n    steps:\n      - run: npm test\n",
    );
    let shown = as_shown(&text_of(&env.preci(dir, &["init"])), "j/npm-test");
    for key in [
        "j/npm-test",
        "\"j/npm-test\"",
        "'j/npm-test'",
        "j/npm-test ",
    ] {
        let entry = |hosted: &str| {
            format!(
                "version: 1\nchecks:\n  {key}:\n    run: [\"npm test\"]\n    shell: true\n{hosted}    # Slow on Mondays\n    timeout: 9m\n    required: false\n    paths: [\"src/**\"]\n    env: {{ \"A\": \"b\" }}\n  other:\n    run: [\"x\"]\n    where: remote\n"
            )
        };
        fx.write(
            ".preci.yml",
            &entry("    where: remote   # needs a database\n"),
        );
        let out = env.preci(dir, &["init", "--yes", "--pick", &shown]);
        assert_eq!(out.status.code(), Some(0), "{key}: {}", text_of(&out));
        let file = fs::read_to_string(dir.join(".preci.yml")).unwrap();
        assert_eq!(file, entry(""), "{key}");
    }
    // The person's own command stays, and so does the entry.
    let own = "version: 1\nchecks:\n  j/npm-test:\n    run: [\"npm test -- --quick\"]\n    shell: true\n    where: remote\n";
    fx.write(".preci.yml", own);
    let out = env.preci(dir, &["init", "--yes", "--pick", &shown]);
    assert_eq!(out.status.code(), Some(1), "{}", text_of(&out));
    assert!(text_of(&out).contains("where: remote"), "{}", text_of(&out));
    assert_eq!(fs::read_to_string(dir.join(".preci.yml")).unwrap(), own);
}

#[test]
fn doctor_does_not_say_that_hosted_checks_hold_a_push() {
    let env = Env::new();
    let fx = fixture("empty");
    fx.write(
        ".preci.yml",
        "version: 1\nchecks:\n  a:\n    run: [\"x\"]\n    where: remote\n",
    );
    let shown = text_of(&env.preci(fx.dir.path(), &["doctor"]));
    assert!(shown.contains("pushes are not checked"), "{shown}");
    assert!(
        !shown.contains("a failing check blocks the push"),
        "{shown}"
    );
}

#[test]
fn init_with_nothing_detected_says_so() {
    let env = Env::new();
    let fx = fixture("empty");
    let out = env.preci(fx.dir.path(), &["init", "--yes"]);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let err = text(&out.stderr);
    assert!(err.contains("no checks"), "{err}");
    assert!(err.contains("is not checked"), "{err}");
    assert!(
        err.trim_end().lines().last().unwrap().contains('`'),
        "{err}"
    );
    assert!(!fx.dir.path().join(".preci.yml").exists());
}

// ---- doctor -----------------------------------------------------------------------------

#[test]
fn doctor_flags_missing_hook() {
    let env = Env::new();
    let fx = repo();
    let add = env.preci(fx.dir.path(), &["add", "claude"]);
    assert!(add.status.success(), "{add:?} {}", text(&add.stderr));
    let settings = env.claude_settings();
    assert!(settings.is_file(), "the hook went into the throwaway home");

    // Healthy first.
    let ok = env.preci(fx.dir.path(), &["doctor"]);
    let ok_out = text(&ok.stdout);
    assert!(
        !ok_out.contains("preci add claude"),
        "nothing to fix yet: {ok_out}"
    );

    // Delete the hook entries.
    let mut json: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&settings).unwrap()).unwrap();
    json.as_object_mut().unwrap().remove("hooks");
    fs::write(&settings, serde_json::to_string_pretty(&json).unwrap()).unwrap();

    let broken = env.preci(fx.dir.path(), &["doctor"]);
    assert_eq!(broken.status.code(), Some(1), "{broken:?}");
    let out = text(&broken.stdout);
    let line = out
        .lines()
        .find(|l| l.contains("preci add claude"))
        .unwrap_or_else(|| panic!("{out}"));
    assert!(line.starts_with('✗'), "{line}");
    assert!(line.contains("fix: preci add claude"), "{line}");

    // --fix restores it, says what it did and re-checks.
    let fixed = env.preci(fx.dir.path(), &["doctor", "--fix"]);
    let fixed_out = text(&fixed.stdout);
    assert_eq!(
        fixed.status.code(),
        Some(0),
        "{fixed_out}\n{}",
        text(&fixed.stderr)
    );
    assert!(fixed_out.contains("preci add claude"), "{fixed_out}");
    let restored = fs::read_to_string(&settings).unwrap();
    assert!(restored.contains("PreToolUse"), "{restored}");
    assert!(restored.contains("pre-tool-use"), "{restored}");

    let again = env.preci(fx.dir.path(), &["doctor"]);
    assert_eq!(again.status.code(), Some(0), "{}", text(&again.stdout));
}

#[test]
fn doctor_all_clear_exits_zero_and_ends_with_a_command() {
    let env = Env::new();
    let fx = repo();
    let out = env.preci(fx.dir.path(), &["doctor"]);
    let stdout = text(&out.stdout);
    assert_eq!(out.status.code(), Some(0), "{stdout}");
    assert!(!stdout.contains('✗'), "{stdout}");
    assert!(stdout.contains('✓'), "{stdout}");
    assert!(
        stdout
            .trim_end()
            .lines()
            .last()
            .unwrap()
            .contains("`preci "),
        "{stdout}"
    );
}

#[test]
fn doctor_json_lists_each_check() {
    let env = Env::new();
    let fx = repo();
    let out = env.preci(fx.dir.path(), &["doctor", "--json"]);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let v: serde_json::Value = preci_testkit::json_of(&out);
    assert_eq!(v["ok"], true);
    let findings = v["findings"].as_array().unwrap();
    assert!(findings.len() >= 8, "{v}");
    for f in findings {
        assert!(f["check"].is_string() && f["ok"].is_boolean() && f["message"].is_string());
    }
}

#[test]
fn doctor_json_with_fix_is_refused_with_the_command_to_run() {
    let env = Env::new();
    let fx = repo();
    let out = env.preci(fx.dir.path(), &["doctor", "--json", "--fix"]);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(
        text(&out.stderr).contains("`preci doctor --fix`"),
        "{out:?}"
    );
}

#[test]
fn doctor_reports_a_broken_settings_file() {
    let env = Env::new();
    let fx = repo();
    let dir = env.cfg.path().join("preci");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("settings.toml"), "guard = [broken").unwrap();
    let out = env.preci(fx.dir.path(), &["doctor"]);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let stdout = text(&out.stdout);
    let line = stdout
        .lines()
        .find(|l| l.contains("settings.toml"))
        .unwrap_or_else(|| panic!("{stdout}"));
    assert!(line.starts_with('✗') && line.contains("fix:"), "{line}");
}

#[test]
fn doctor_shows_the_last_five_hook_errors_with_timestamps() {
    let env = Env::new();
    let fx = repo();
    let state = fx.repo.common_dir.join("preci");
    fs::create_dir_all(&state).unwrap();
    let now = time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap();
    let mut log = String::new();
    for i in 1..=7 {
        log.push_str(&format!("{now} claude pre-tool-use: boom number {i}\n"));
    }
    fs::write(state.join("hook-errors.log"), log).unwrap();
    let out = env.preci(fx.dir.path(), &["doctor"]);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let stdout = text(&out.stdout);
    assert!(
        stdout.contains("boom number 7") && stdout.contains("boom number 3"),
        "{stdout}"
    );
    assert!(
        !stdout.contains("boom number 2"),
        "only the last five: {stdout}"
    );
    assert!(stdout.contains(&now), "timestamps are kept: {stdout}");
    let line = stdout.lines().find(|l| l.starts_with('✗')).unwrap();
    assert!(
        line.contains("hook-errors.log") && line.contains("fix:"),
        "{line}"
    );
}

#[test]
fn doctor_flags_a_deleted_settings_file() {
    let env = Env::new();
    let fx = repo();
    let add = env.preci(fx.dir.path(), &["add", "claude"]);
    assert!(add.status.success(), "{}", preci_testkit::told(&add));
    fs::remove_file(env.claude_settings()).unwrap();
    let out = env.preci(fx.dir.path(), &["doctor"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(text(&out.stdout).contains("fix: preci add claude"));
}

#[test]
fn doctor_treats_mcp_as_optional_information() {
    let env = Env::new();
    let fx = repo();
    let out = env.preci(fx.dir.path(), &["doctor"]);
    let stdout = text(&out.stdout);
    let line = stdout
        .lines()
        .find(|l| l.contains("search tools"))
        .unwrap_or_else(|| panic!("{stdout}"));
    assert_eq!(
        line,
        "· search tools not registered (optional) — add: preci add mcp"
    );
    assert_eq!(out.status.code(), Some(0), "{stdout}");
}

#[test]
fn doctor_outside_a_repo_skips_the_repo_checks() {
    let env = Env::new();
    let dir = tempfile::tempdir().unwrap();
    let out = env.preci(dir.path(), &["doctor"]);
    let stdout = text(&out.stdout);
    assert_eq!(out.status.code(), Some(0), "{stdout}");
    assert!(
        stdout.contains("- state folder: skipped (not in a git repo)"),
        "{stdout}"
    );
    assert!(stdout.contains("- run index: skipped"), "{stdout}");
}

#[test]
fn doctor_does_not_create_the_state_folder() {
    let env = Env::new();
    let fx = repo();
    let state = fx.repo.common_dir.join("preci");
    assert!(!state.exists());
    let out = env.preci(fx.dir.path(), &["doctor"]);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert!(!state.exists(), "doctor left the state folder alone");
    assert!(text(&out.stdout).contains("not created yet"));
}

// ---- the screen after the choice, with the real parts -------------------------------------

/// The screen from the header to the undo line, as the brief has it.
const SCREEN: &str = "preci — checks your code before CI does

Found: Node project · 3 checks (lint, typecheck, test) · Claude Code installed

What should preci set up?  (space to toggle, enter to confirm)
 [x] Claude Code   run checks when Claude pushes or opens a PR
 [x] Search tools  let agents search full logs instead of reading them
 [x] Test guard    warn when tests are skipped or deleted
 [ ] Codex         same, for Codex
 [x] Git hook      run checks on every git push (humans too)
 [ ] Signoff       show reviewers on GitHub that the checks passed
 [ ] Copilot CLI   same, for Copilot CLI (beta)
 [ ] Cursor        same, for Cursor (beta)
 [ ] CI failures   a short digest of a failed GitHub Actions run, through gh
 [ ] Savings       count what preci stopped and skipped, on this computer only
 [ ] Fixes         repair what a formatter or linter found, with a way back
 [ ] Safe builds   keep Claude's own builds and tests from filling the memory

✓ Done. Try it: ask Claude to push a change — or run `preci run` now.
Undo anything with `preci remove <part>`.
There is more, such as checks shared by many repos: `preci add` lists it all.
";

/// PATH without any folder that holds the command of a real (or stub) agent.
fn path_without_agents() -> std::ffi::OsString {
    let exe = preci_testkit::preci_exe();
    let has_agent = |d: &Path| {
        [
            "claude", "codex", "copilot", "cursor", "grok", "droid", "devin", "qwen", "gemini",
            "opencode", "amp",
        ]
        .iter()
        .any(|n| {
            ["", ".exe", ".cmd", ".bat", ".ps1"]
                .iter()
                .any(|x| d.join(format!("{n}{x}")).is_file())
        })
    };
    let mut paths = vec![exe.parent().unwrap().to_path_buf()];
    paths.extend(
        std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
            .filter(|d| !has_agent(d)),
    );
    std::env::join_paths(paths).unwrap()
}

/// Run setup with `ticked` standing in for the menu (debug builds only).
fn choose(env: &Env, dir: &Path, ticked: &str, agents: bool) -> (Option<i32>, String) {
    let mut cmd = env.cmd(dir, &[]);
    cmd.env("PRECI_TEST_SETUP_SELECTION", ticked)
        .env("HOME", env.home.path())
        .env("USERPROFILE", env.home.path())
        .env_remove("CODEX_HOME");
    // Never the machine's own agents: only the stub `claude`, or none.
    let mut path = std::env::split_paths(&path_without_agents()).collect::<Vec<_>>();
    if agents {
        path.insert(0, env.bin.path().to_path_buf());
    }
    cmd.env("PATH", std::env::join_paths(path).unwrap());
    let out = cmd.output().unwrap();
    (out.status.code(), text(&out.stdout))
}

#[test]
fn default_success_is_the_screen_byte_for_byte() {
    let env = Env::new();
    let fx = repo();
    let (code, out) = choose(&env, fx.dir.path(), "claude,mcp,guard,git-hook", true);
    assert_eq!(out, SCREEN);
    assert_eq!(code, Some(0));
}

#[test]
fn setting_up_codex_says_to_trust_its_hooks() {
    let env = Env::new();
    let fx = repo();
    let (code, out) = choose(&env, fx.dir.path(), "guard,codex", true);
    assert!(out.contains("✓ Done."), "{out}");
    assert!(out.contains("\n\nOne more step:\n  Codex:"), "{out}");
    assert!(out.contains("/hooks"), "{out}");
    assert_eq!(code, Some(0), "{out}");
}

#[test]
fn signoff_leaves_no_step_for_the_person() {
    let env = Env::new();
    let fx = repo();
    let (code, out) = choose(&env, fx.dir.path(), "guard,signoff", true);
    assert!(
        out.contains("✓ Done") && !out.contains("more step"),
        "{out}"
    );
    assert_eq!(code, Some(0), "{out}");
}

#[test]
fn a_missing_claude_cli_is_not_shown_as_success() {
    let env = Env::new();
    let fx = repo();
    let (code, out) = choose(&env, fx.dir.path(), "claude", false);
    assert!(out.contains("Could not set up: claude — "), "{out}");
    assert!(out.contains("MCP server was not registered"), "{out}");
    assert!(out.contains("Run: preci add claude"), "{out}");
    assert!(!out.contains("✓ Done"), "{out}");
    assert_eq!(code, Some(1), "{out}");
}

#[test]
fn a_failed_part_comes_first_and_nothing_says_done() {
    let env = Env::new();
    let fx = repo();
    fs::create_dir_all(env.claude_settings().parent().unwrap()).unwrap();
    fs::write(env.claude_settings(), "not json").unwrap();
    let (code, out) = choose(&env, fx.dir.path(), "claude,guard,git-hook", true);
    let result = out.split("\n\n").nth(3).unwrap();
    assert!(result.starts_with("Could not set up: claude — "), "{out}");
    let first = result.lines().next().unwrap();
    assert!(first.ends_with("Run: preci add claude"), "{out}");
    assert!(!out.contains('✓') && !out.contains("Try it"), "{out}");
    assert!(out.contains("These are set up: guard, git-hook."), "{out}");
    assert_eq!(code, Some(1), "{out}");
}

#[test]
fn nothing_installed_prints_no_done_line() {
    let env = Env::new();
    let fx = repo();
    // Unticking the guard turns it off, which installs nothing.
    let (code, out) = choose(&env, fx.dir.path(), "mcp", false);
    assert!(
        out.contains("Could not set up: mcp — neither Claude Code nor Codex was found"),
        "{out}"
    );
    assert!(out.contains("Run: preci add mcp"), "{out}");
    assert!(!out.contains("✓ Done"), "{out}");
    assert!(out.contains("Undo anything"), "{out}");
    assert_eq!(code, Some(1), "{out}");
}

#[test]
fn another_hook_manager_is_shown_with_its_snippet() {
    let env = Env::new();
    let fx = repo();
    fx.write("lefthook.yml", "pre-commit:\n  commands: {}\n");
    let (code, out) = choose(&env, fx.dir.path(), "guard,git-hook", true);
    assert!(out.contains("Could not set up: git-hook — "), "{out}");
    assert!(out.contains("Run: preci add git-hook\n"), "{out}");
    let snippet = out.split("Run: preci add git-hook\n").nth(1).unwrap();
    assert!(snippet.contains("pre-push"), "{out}");
    assert_eq!(code, Some(1), "{out}");
}

#[test]
fn add_claude_without_the_cli_keeps_its_own_text() {
    let env = Env::new();
    let fx = repo();
    let mut cmd = env.cmd(fx.dir.path(), &["add", "claude"]);
    cmd.env("PATH", path_without_agents());
    let out = cmd.output().unwrap();
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert!(text(&out.stderr).contains(
        "preci: Claude Code CLI not found, so the MCP server was not registered. Install it, then run: preci add claude"
    ));
    assert!(text(&out.stdout).contains("preci: Claude Code is set up."));
}

/// Run preci where no `claude` or `codex` command exists.
fn without_agents(env: &Env, dir: &Path, args: &[&str]) -> String {
    let mut cmd = env.cmd(dir, args);
    cmd.env("PATH", path_without_agents());
    text(&cmd.output().unwrap().stdout)
}

const NO_SEARCH_TOOLS: &str = "search tools (the MCP server) are not registered in Claude Code";

#[test]
fn doctor_and_status_say_when_the_hooks_are_in_but_the_mcp_server_is_not() {
    let env = Env::new();
    let fx = repo();
    without_agents(&env, fx.dir.path(), &["add", "claude"]);
    for cmd in ["doctor", "status"] {
        let out = without_agents(&env, fx.dir.path(), &[cmd]);
        assert!(out.contains(NO_SEARCH_TOOLS), "{cmd}: {out}");
        assert!(out.contains("preci add claude"), "{cmd}: {out}");
    }
    let out = without_agents(&env, fx.dir.path(), &["status", "--json"]);
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert!(
        v["claude_problem"]
            .as_str()
            .unwrap()
            .contains(NO_SEARCH_TOOLS),
        "{v}"
    );
    assert_eq!(v["next"], "preci add claude", "{v}");

    // Once the command exists, `--fix` registers the server and the message is gone.
    let fixed = text(&env.preci(fx.dir.path(), &["doctor", "--fix"]).stdout);
    assert!(fixed.contains("Fixing: preci add claude\n"), "{fixed}");
    let calls = fs::read_to_string(env.bin.path().join("claude-calls.txt")).unwrap();
    assert!(calls.contains("mcp add"), "{calls}");
    for cmd in ["doctor", "status"] {
        let out = text(&env.preci(fx.dir.path(), &[cmd]).stdout);
        assert!(!out.contains(NO_SEARCH_TOOLS), "{cmd}: {out}");
    }
}

#[test]
fn a_project_install_without_the_mcp_server_is_fixed_in_the_project() {
    let env = Env::new();
    let fx = repo();
    without_agents(&env, fx.dir.path(), &["add", "claude", "--project"]);
    for cmd in ["doctor", "status"] {
        let out = without_agents(&env, fx.dir.path(), &[cmd]);
        assert!(out.contains(NO_SEARCH_TOOLS), "{cmd}: {out}");
        assert!(out.contains("preci add claude --project"), "{cmd}: {out}");
    }
}

#[test]
fn a_second_setup_run_still_reports_the_missing_mcp_server() {
    let env = Env::new();
    let fx = repo();
    for _ in 0..2 {
        let (code, out) = choose(&env, fx.dir.path(), "claude", false);
        assert!(out.contains("Could not set up: claude — "), "{out}");
        assert!(out.contains("MCP server was not registered"), "{out}");
        assert_eq!(code, Some(1), "{out}");
    }
    // With the command there, running setup again finishes the job.
    let (code, out) = choose(&env, fx.dir.path(), "claude,guard", true);
    assert!(out.contains("✓ Done"), "{out}");
    assert_eq!(code, Some(0), "{out}");
    let calls = fs::read_to_string(env.bin.path().join("claude-calls.txt")).unwrap();
    assert!(calls.contains("mcp add"), "{calls}");
}

#[test]
fn doctor_and_status_follow_claude_config_dir() {
    let env = Env::new();
    let fx = repo();
    let moved = env.home.path().join("moved-claude");
    let run = |args: &[&str], dir: Option<&Path>| {
        let mut cmd = env.cmd(fx.dir.path(), args);
        if let Some(d) = dir {
            cmd.env("CLAUDE_CONFIG_DIR", d);
        }
        text(&cmd.output().unwrap().stdout)
    };
    let elsewhere = "Claude Code reads its settings from";

    // Hooks in ~/.claude do nothing once Claude Code reads another folder.
    run(&["add", "claude"], None);
    for cmd in ["doctor", "status"] {
        assert!(!run(&[cmd], None).contains(elsewhere), "{cmd}");
        let out = run(&[cmd], Some(&moved));
        assert!(out.contains(elsewhere), "{cmd}: {out}");
        assert!(out.contains(&moved.display().to_string()), "{cmd}: {out}");
        assert!(out.contains("preci add claude"), "{cmd}: {out}");
        assert!(!out.contains("--project"), "{cmd}: {out}");
    }

    // The suggested command puts them where Claude Code looks.
    run(&["doctor", "--fix"], Some(&moved));
    assert!(moved.join("settings.json").is_file());
    for cmd in ["doctor", "status"] {
        let out = run(&[cmd], Some(&moved));
        assert!(!out.contains(elsewhere), "{cmd}: {out}");
    }

    // Entries missing from that folder are a user install, not a project one.
    fs::write(moved.join("settings.json"), "{}").unwrap();
    let out = run(&["doctor"], Some(&moved));
    assert!(out.contains("fix: preci add claude\n"), "{out}");
    assert!(!out.contains("--project"), "{out}");
}

#[test]
fn the_mcp_part_and_the_claude_part_share_one_registration_in_a_moved_folder() {
    let env = Env::new();
    let fx = repo();
    let moved = env.home.path().join("moved-claude");
    let run = |args: &[&str]| {
        let mut cmd = env.cmd(fx.dir.path(), args);
        cmd.env("CLAUDE_CONFIG_DIR", &moved);
        assert!(cmd.output().unwrap().status.success(), "{args:?}");
    };
    run(&["add", "claude"]);
    run(&["add", "mcp"]);
    run(&["remove", "mcp"]);
    let calls = fs::read_to_string(env.bin.path().join("claude-calls.txt")).unwrap();
    assert!(!calls.contains("mcp remove"), "{calls}");
}

/// A workflow or a script can hold a real key. What preci says about it goes to the screen, to an
/// agent and into its logs, so no text shows the key whole.
#[test]
fn a_key_is_never_shown_whole() {
    let env = Env::new();
    let fx = fixture("empty");
    let dir = fx.dir.path();
    // Put together here, because GitHub's scanner refuses files that hold one.
    let known = ["sk_live_", "4eC39HqLyjWDarjtT1zdp7dc"].concat();
    let random = ["a8Kx02mQpL5v", "Tz91RnYcW3eU"].concat();
    let workflow = format!(
        "on: push\njobs:\n  a:\n    runs-on: ubuntu-latest\n    steps:\n      - run: npm test\n        env: {{ STRIPE_KEY: {known} }}\n      - run: PAY_TOKEN={random} npx jest --ci\n      - run: npm run unit\n"
    );
    fx.write(".github/workflows/ci.yml", &workflow);
    let scripts = format!(
        r#"{{"scripts":{{"test":"jest","unit":"cross-env PAYMENT={known} jest","ship":"PAY_TOKEN={random} vercel deploy"}}}}"#
    );
    fx.write("package.json", &scripts);
    let shown = |args: &[&str]| {
        let said = text_of(&env.preci(dir, args));
        assert!(
            [&known, &random].iter().all(|key| {
                !said.contains(key.as_str()) && !said.contains(&key[8..].to_lowercase())
            }),
            "{args:?} shows a key whole"
        );
        said
    };
    let agent = shown(&["setup", "--agent"]);
    assert!(agent.contains("sk_live_***"), "{agent}");
    for name in ["ship", "a/npm-run-unit", "nothing"] {
        shown(&["init", "--yes", "--pick", name]);
    }
    let said = shown(&["init", "--yes"]);
    assert!(said.contains("STRIPE_KEY: ***"), "{said}");
    shown(&["doctor"]);
}
