//! `preci run --clean`, and a push with `clean: true`: the checks run on a clean copy of `HEAD`, and
//! get a short list of variables.

use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};

use preci_testkit::{
    FixtureRepo, fake_tool_path, fixture, preci_command, sandboxed, told, write_program,
};
use serde_json::Value;

fn quoted(path: &Path) -> String {
    serde_json::to_string(&path.to_string_lossy().replace('\\', "/")).unwrap()
}

/// `[fake-tool, <args>]`, where `args` is the rest of a YAML list.
fn tool(args: &str) -> String {
    format!("[{}, {args}]", quoted(&fake_tool_path()))
}

fn git(dir: &Path, args: &[&str]) {
    let out = sandboxed("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {}", text(&out));
}

fn text(out: &Output) -> String {
    let (said, err) = (&out.stdout, &out.stderr);
    String::from_utf8_lossy(said).into_owned() + &String::from_utf8_lossy(err)
}

/// A repo whose last commit has this `.preci.yml`.
fn repo(yml: &str) -> FixtureRepo {
    let fx = fixture("empty");
    fx.write(".gitignore", "*.ignored\nnode_modules/\n");
    fx.write(".preci.yml", &format!("version: 1\n{yml}"));
    commit(&fx);
    fx
}

fn commit(fx: &FixtureRepo) {
    git(fx.dir.path(), &["add", "-A"]);
    git(fx.dir.path(), &["commit", "-q", "-m", "more"]);
}

fn preci(fx: &FixtureRepo, args: &[&str]) -> Command {
    let mut cmd = preci_command();
    cmd.current_dir(fx.dir.path()).args(args);
    cmd
}

#[track_caller]
fn says(cmd: &mut Command, code: i32) -> String {
    let out = cmd.output().unwrap();
    assert_eq!(out.status.code(), Some(code), "{}", told(&out));
    text(&out)
}

fn report(fx: &FixtureRepo, args: &[&str]) -> Value {
    let args = [&["run", "--json"], args].concat();
    let out = preci(fx, &args).output().unwrap();
    preci_testkit::json_of(&out)
}

/// The log of check `test` in the newest run.
fn log(fx: &FixtureRepo) -> String {
    let runs = preci_core::paths::PreciPaths::for_repo(&fx.repo).runs;
    let logs = std::fs::read_dir(runs).unwrap().flatten();
    let logs = logs.map(|run| run.path().join("test.log"));
    let newest = logs
        .filter_map(|log| Some((log.metadata().ok()?.modified().ok()?, log)))
        .max()
        .expect("a run has a log");
    String::from_utf8_lossy(&std::fs::read(newest.1).unwrap()).into_owned()
}

/// Whether the file was there. It is gone afterwards.
fn taken(file: &Path) -> bool {
    std::fs::remove_file(file).is_ok()
}

/// A check that passes only where `file` exists.
fn needs(file: &str) -> String {
    tool(&format!(
        "--wait-for-file, \"{file}\", --wait-cap-ms, \"100\""
    ))
}

#[test]
fn a_file_that_only_this_computer_has_is_missed() {
    let fx = repo(&format!(
        "checks:\n  test: {{ run: {} }}\n",
        needs("only.ignored")
    ));
    fx.write("only.ignored", "x");
    says(&mut preci(&fx, &["run"]), 0);
    let said = says(&mut preci(&fx, &["run", "--clean"]), 1);
    assert!(said.contains("so commit your fix before"), "{said}");
    for word in ["not verified", "org server", "verified run"] {
        assert!(!said.contains(word), "{word}: {said}");
    }
}

#[test]
fn a_variable_of_the_shell_does_not_reach_a_check_and_is_named() {
    // The tool prints `NAME=value`, and exits with 1.
    let check = |extra: &str| {
        let run = tool("--print-env, MY_LAPTOP_VAR, --exit, \"1\"");
        repo(&format!("checks:\n  test: {{ run: {run}{extra} }}\n"))
    };
    let fx = check("");
    let run = |fx: &FixtureRepo, args: &[&str]| {
        let mut cmd = preci(fx, args);
        cmd.env("MY_LAPTOP_VAR", "s3cret").env("NOBODY_ASKS", "x");
        says(&mut cmd, 1)
    };
    assert!(!run(&fx, &["run"]).contains("not passed"));
    for args in [&["run", "--clean"][..], &["run", "--clean", "--agent"]] {
        let said = run(&fx, args);
        assert!(said.contains("were not passed: MY_LAPTOP_VAR."), "{said}");
        assert!(!said.contains("s3cret"), "{said}");
        assert!(!said.contains("NOBODY_ASKS"), "{said}");
    }

    let fx = check(", env: { MY_LAPTOP_VAR: ours }");
    let said = run(&fx, &["run", "--clean"]);
    assert!(!said.contains("not passed"), "{said}");
    let log = log(&fx);
    assert!(log.contains("MY_LAPTOP_VAR=ours"), "{log}");
}

#[test]
fn a_check_gets_ci_and_no_config_of_the_person() {
    for (name, wanted) in [
        ("CI", "CI=true"),
        ("NPM_CONFIG_USERCONFIG", "NPM_CONFIG_USERCONFIG="),
        ("GIT_CONFIG_NOSYSTEM", "GIT_CONFIG_NOSYSTEM=1"),
    ] {
        let run = tool(&format!("--print-env, {name}, --exit, \"1\""));
        let fx = repo(&format!("checks:\n  test: {{ run: {run} }}\n"));
        says(preci(&fx, &["run", "--clean"]).env_remove("CI"), 1);
        let log = log(&fx);
        assert!(log.contains(wanted), "{name}: {log}");
    }
}

#[test]
fn what_is_not_committed_is_left_out_and_said() {
    let fx = repo(&format!(
        "checks:\n  test: {{ run: {} }}\n",
        needs("new.txt")
    ));
    fx.write("new.txt", "x");
    for args in [&["run", "--clean"][..], &["run", "--clean", "--agent"]] {
        let said = says(&mut preci(&fx, args), 1);
        assert!(said.contains("not committed: new.txt"), "{said}");
    }
    commit(&fx);
    let said = says(&mut preci(&fx, &["run", "--clean"]), 0);
    assert!(!said.contains("not committed"), "{said}");
}

#[test]
fn setup_runs_once_and_a_pass_is_kept_apart() {
    let place = tempfile::tempdir().unwrap();
    let (setup_ran, check_ran) = (place.path().join("setup"), place.path().join("check"));
    let fx = repo(&format!(
        "setup: [{}, [git, init, -q, node_modules]]\nchecks:\n  test: {{ run: {} }}\n",
        tool(&format!("--touch-file, {}", quoted(&setup_ran))),
        tool(&format!("--touch-file, {}", quoted(&check_ran))),
    ));
    says(&mut preci(&fx, &["run"]), 0);
    assert!(taken(&check_ran) && !taken(&setup_ran));

    // The pass from before was one with the files and variables of this computer.
    let first = report(&fx, &["--clean"]);
    assert_eq!(first["checks"][0]["status"], "passed", "{first}");
    assert!(taken(&check_ran) && taken(&setup_ran));
    let second = report(&fx, &["--clean"]);
    assert_eq!(second["checks"][0]["status"], "cached", "{second}");
    assert!(!taken(&check_ran) && !taken(&setup_ran));
    says(&mut preci(&fx, &["run", "--clean", "--fresh"]), 0);
    assert!(taken(&check_ran) && taken(&setup_ran));
    assert!(!fx.dir.path().join("node_modules").exists());
}

/// Cargo marks its `target` this way.
#[test]
fn only_a_folder_that_says_it_is_a_cache_stays() {
    let script = r#"
        const fs = require("fs");
        const had = ["target", "out"].map((d) => fs.existsSync(d));
        console.log("had", ...had);
        for (const dir of ["target", "out"]) fs.mkdirSync(dir, { recursive: true });
        fs.writeFileSync("out/file", "x");
        fs.writeFileSync("target/CACHEDIR.TAG", "Signature: 8a477f597d28d172789f06886806bc55\n");
        process.exit(1);
    "#;
    let fx = repo("checks:\n  test: { run: [node, build.js] }\n");
    fx.write("build.js", script);
    commit(&fx);
    for (args, had) in [
        (&["run", "--clean"][..], "had false false"),
        (&["run", "--clean"], "had true false"),
        (&["run", "--clean", "--fresh"], "had false false"),
        (&["verify", "--no-submit"], "had false false"),
    ] {
        says(&mut preci(&fx, args), 1);
        let log = log(&fx);
        assert!(log.contains(had), "{args:?}: {log}");
    }
}

#[test]
fn a_failed_setup_names_the_variable_too() {
    let fx = repo(&format!(
        "setup: [{}]\nchecks:\n  test: {{ run: {} }}\n",
        tool("--print-env, MY_LAPTOP_VAR, --exit, \"1\""),
        tool("--exit, \"0\"")
    ));
    let mut cmd = preci(&fx, &["run", "--clean"]);
    let said = says(cmd.env("MY_LAPTOP_VAR", "s3cret"), 1);
    assert!(said.contains("were not passed: MY_LAPTOP_VAR."), "{said}");
    assert!(!said.contains("s3cret"), "{said}");
}

#[test]
fn missing_packages_are_explained_by_the_missing_setup() {
    let fx = repo(&format!(
        "checks:\n  test: {{ run: {} }}\n",
        needs("node_modules/there")
    ));
    fx.write("node_modules/there", "x");
    let said = says(&mut preci(&fx, &["run", "--clean"]), 1);
    assert!(
        said.contains("the clean copy has no node_modules"),
        "{said}"
    );
    assert!(said.contains("`setup: [npm ci]`"), "{said}");
}

#[test]
fn another_version_than_the_repo_asks_for_is_said_in_one_line() {
    let fx = repo(&format!(
        "checks:\n  test: {{ run: {} }}\n",
        tool("--exit, \"0\"")
    ));
    fx.write(".nvmrc", "1.2.3\n");
    commit(&fx);
    let said = says(&mut preci(&fx, &["run", "--clean"]), 0);
    let lines: Vec<&str> = said.lines().filter(|l| l.contains("1.2.3")).collect();
    assert_eq!(lines.len(), 1, "{said}");
    assert!(lines[0].contains("instead of 1.2.3 in .nvmrc"), "{said}");
}

#[test]
fn verify_gives_a_check_the_same_variables() {
    let run = tool("--print-env, MY_LAPTOP_VAR, --exit, \"1\"");
    let fx = repo(&format!("checks:\n  test: {{ run: {run} }}\n"));
    let mut cmd = preci(&fx, &["verify", "--no-submit"]);
    let said = says(cmd.env("MY_LAPTOP_VAR", "s3cret"), 1);
    assert!(said.contains("were not passed: MY_LAPTOP_VAR."), "{said}");
    let log = log(&fx);
    assert!(!log.contains("s3cret"), "{log}");
}

/// A push that `clean: true` on the default branch sends to a clean copy.
#[test]
fn a_push_is_checked_clean_when_the_default_branch_says_so() {
    for (on_main, here, code) in [(true, false, 1), (false, true, 0)] {
        let yml = |clean: bool| {
            let run = needs("only.ignored");
            format!("version: 1\nguard: warn\nclean: {clean}\nchecks:\n  test: {{ run: {run} }}\n")
        };
        let fx = repo("checks: {}\n");
        fx.write(".preci.yml", &yml(on_main));
        commit(&fx);
        let remote = tempfile::tempdir().unwrap();
        git(remote.path(), &["init", "-q", "--bare", "-b", "main"]);
        let bare = remote.path().to_string_lossy().replace('\\', "/");
        let dir = fx.dir.path();
        git(dir, &["remote", "add", "origin", &bare]);
        git(dir, &["push", "-q", "origin", "HEAD:main"]);
        git(dir, &["fetch", "-q", "origin"]);
        git(dir, &["checkout", "-q", "-b", "feature"]);
        fx.write(".preci.yml", &yml(here));
        commit(&fx);
        fx.write("only.ignored", "x");
        says(&mut preci(&fx, &["run"]), 0);
        let said = says(&mut preci(&fx, &["run", "--for-push", "--approved"]), code);
        assert!(!said.contains("waits"), "{said}");
    }
}

// What the working copy must not lend to a clean run.

/// `node_modules/.bin/mytool` in `dir`: a program that exits with 0.
fn own_tool(dir: &Path) -> std::path::PathBuf {
    let bin = dir.join("node_modules").join(".bin");
    std::fs::create_dir_all(&bin).unwrap();
    let name = format!("mytool{}", std::env::consts::EXE_SUFFIX);
    std::fs::copy(fake_tool_path(), bin.join(name)).unwrap();
    bin
}

fn first_in_path(cmd: &mut Command, dir: &Path) {
    let path = std::env::var_os("PATH").unwrap();
    let all = std::iter::once(dir.to_path_buf()).chain(std::env::split_paths(&path));
    cmd.env("PATH", std::env::join_paths(all).unwrap());
}

/// `npm run` and a venv put such folders first in the PATH.
#[test]
fn a_program_of_the_working_copy_is_not_found() {
    for run in ["[mytool, --exit, \"0\"]", "mytool --exit 0, shell: true"] {
        let fx = repo(&format!("checks:\n  test: {{ run: {run} }}\n"));
        let others = tempfile::tempdir().unwrap();
        let other = others.path().join("tree");
        let there = other.to_string_lossy().into_owned();
        git(
            fx.dir.path(),
            &["worktree", "add", "-q", "--detach", &there],
        );
        for (dir, own) in [(fx.dir.path(), true), (&other, false)] {
            let bin = own_tool(dir);
            let with_bin = |args: &[&str], code: i32| {
                let mut cmd = preci(&fx, args);
                first_in_path(&mut cmd, &bin);
                says(&mut cmd, code)
            };
            with_bin(&["run", "--fresh"], 0);
            for args in [&["run", "--clean"][..], &["verify", "--no-submit"]] {
                let said = with_bin(args, 1);
                assert!(said.contains("mytool"), "{args:?} {run}: {said}");
                if own && run.starts_with('[') {
                    let says = "is only in `node_modules/.bin` of your working copy";
                    assert!(said.contains(says), "{args:?}: {said}");
                }
            }
        }
    }
}

/// Both `setup` and a check, with a variable that is on the list.
#[test]
fn a_variable_that_leads_into_the_working_copy_is_not_passed() {
    let prints = tool("--print-env, JAVA_HOME, --exit, \"1\"");
    let ok = tool("--exit, \"0\"");
    for yml in [
        format!("checks:\n  test: {{ run: {prints} }}\n"),
        format!("setup: [{prints}]\nchecks:\n  test: {{ run: {ok} }}\n"),
    ] {
        let fx = repo(&yml);
        for (home, passed) in [
            (fx.dir.path().join("jdk"), false),
            (std::env::temp_dir(), true),
        ] {
            let mut cmd = preci(&fx, &["run", "--clean", "--fresh", "--json"]);
            let out = cmd.env("JAVA_HOME", &home).output().unwrap();
            assert_eq!(out.status.code(), Some(1), "{}", text(&out));
            let runs = preci_core::paths::PreciPaths::for_repo(&fx.repo).runs;
            let said = every_log(&runs);
            let wanted = format!("JAVA_HOME={}", home.display());
            assert_eq!(said.contains(&wanted), passed, "{yml} {said}");
        }
    }
}

/// All logs below `dir`.
fn every_log(dir: &Path) -> String {
    let mut all = String::new();
    for entry in std::fs::read_dir(dir).unwrap().flatten() {
        let path = entry.path();
        if path.is_dir() {
            all.push_str(&every_log(&path));
        } else if path.extension().is_some_and(|e| e == "log") {
            all.push_str(&String::from_utf8_lossy(&std::fs::read(&path).unwrap()));
        }
    }
    all
}

/// As many tests as `tests.txt` says, and twice as many with a variable that a clean run doesn't pass.
const COUNTED: &str = r#"
    const fs = require("fs");
    const n = Number(fs.readFileSync("tests.txt", "utf8")) * (process.env.MY_DB ? 2 : 1);
    const one = (_, i) => `<testcase classname="a" name="t${i}"/>`;
    const all = Array.from({ length: n }, one).join("");
    fs.mkdirSync("out", { recursive: true });
    fs.writeFileSync("out/junit.xml", `<testsuite name="a" tests="${n}">${all}</testsuite>`);
"#;

/// A repo with [`COUNTED`] on `main` and five tests, on a branch.
fn counted() -> FixtureRepo {
    let check = "{ run: [node, t.js], kind: test, report: { format: junit, path: out/junit.xml } }";
    let fx = repo(&format!("guard: block\nchecks:\n  test: {check}\n"));
    fx.write(".gitignore", "out/\n");
    fx.write("t.js", COUNTED);
    fx.write("tests.txt", "5");
    commit(&fx);
    fx
}

fn on_a_branch(fx: &FixtureRepo, tests: &str) {
    git(fx.dir.path(), &["checkout", "-q", "-B", "feature", "main"]);
    fx.write("tests.txt", tests);
    fx.write("more.txt", tests);
    commit(fx);
}

fn drops(report: &Value) -> bool {
    report["guard"].to_string().contains("test_count_drop")
}

/// A clean run has fewer tests here because a variable is missing, not because someone took them out.
#[test]
fn a_clean_run_and_a_plain_one_do_not_share_a_test_count() {
    let run = |fx: &FixtureRepo, clean: bool| {
        let args = [
            &["run", "--json"][..],
            if clean { &["--clean"] } else { &[] },
        ]
        .concat();
        let out = preci(fx, &args).env("MY_DB", "x").output().unwrap();
        preci_testkit::json_of(&out)
    };
    // The newest run of the base is a clean one with 5 tests, the plain one had 10.
    let fx = counted();
    git(fx.dir.path(), &["checkout", "-q", "main"]);
    run(&fx, false);
    run(&fx, true);
    on_a_branch(&fx, "3");
    let plain = run(&fx, false);
    assert!(drops(&plain), "6 of 10 tests: {plain}");
    assert_eq!(plain["clean"], Value::Null, "{plain}");
    let clean = run(&fx, true);
    assert!(drops(&clean), "3 of 5 tests: {clean}");
    assert_eq!(clean["clean"], true, "{clean}");

    // The base has only a plain run.
    let fx = counted();
    git(fx.dir.path(), &["checkout", "-q", "main"]);
    run(&fx, false);
    on_a_branch(&fx, "5");
    let clean = run(&fx, true);
    assert!(!drops(&clean), "5 of 5 tests: {clean}");
}

/// `mk.js` makes what `lock.json` says, as a package manager does.
const INSTALL: &str = r#"
    const fs = require("fs");
    const name = JSON.parse(fs.readFileSync("package-lock.json", "utf8")).name;
    fs.rmSync("node_modules", { recursive: true, force: true });
    fs.mkdirSync("node_modules", { recursive: true });
    fs.writeFileSync("node_modules/" + name, "x");
"#;

/// A check that needs the package `there`, on a branch from a `main` that has it.
fn with_packages(more: &str) -> FixtureRepo {
    let run = needs("node_modules/there");
    let fx = repo(&format!(
        "setup: [[node, mk.js]]\nchecks:\n  test: {{ run: {run}{more} }}\n"
    ));
    fx.write("mk.js", INSTALL);
    fx.write("package-lock.json", "{ \"name\": \"there\" }");
    fx.write("t.js", "1");
    commit(&fx);
    git(fx.dir.path(), &["checkout", "-q", "-b", "feature"]);
    fx
}

#[test]
fn a_pass_does_not_outlive_the_setup_it_ran_with() {
    let fx = with_packages("");
    says(&mut preci(&fx, &["run", "--clean"]), 0);
    let again = report(&fx, &["--clean"]);
    assert_eq!(again["checks"][0]["status"], "cached", "{again}");
    // Not committed: `setup` counts as it is in the working copy.
    let yml = std::fs::read_to_string(fx.dir.path().join(".preci.yml")).unwrap();
    fx.write(
        ".preci.yml",
        &yml.replace("[node, mk.js]", "[node, --version]"),
    );
    says(&mut preci(&fx, &["run", "--clean"]), 1);
}

#[test]
fn a_pass_does_not_outlive_the_packages_it_ran_with() {
    let fx = with_packages(", paths: [t.js]");
    fx.write("t.js", "2");
    commit(&fx);
    says(&mut preci(&fx, &["run", "--clean"]), 0);
    // Files that `setup` doesn't read change nothing.
    fx.write("notes.txt", "x");
    commit(&fx);
    let same = report(&fx, &["--clean"]);
    assert_eq!(same["checks"][0]["status"], "cached", "{same}");
    fx.write("package-lock.json", "{ \"name\": \"gone\" }");
    commit(&fx);
    says(&mut preci(&fx, &["run", "--clean"]), 1);
}

/// `paths` names no lock file, and the check uses what comes from it.
#[test]
fn new_packages_run_a_check_whose_paths_did_not_change() {
    let fx = with_packages(", paths: [t.js]");
    fx.write("notes.txt", "x");
    commit(&fx);
    let other = report(&fx, &["--clean"]);
    let status = other["checks"][0]["status"].as_str().unwrap_or("none");
    assert_ne!(status, "passed", "{other}");
    fx.write("package-lock.json", "{ \"name\": \"gone\" }");
    commit(&fx);
    says(&mut preci(&fx, &["run", "--clean"]), 1);
}

/// A repo on a branch of a `main` that has `yml`, and the server it was pushed to.
fn pushed(yml: &str) -> (FixtureRepo, tempfile::TempDir) {
    let fx = repo(yml);
    let remote = tempfile::tempdir().unwrap();
    git(remote.path(), &["init", "-q", "--bare", "-b", "main"]);
    let bare = remote.path().to_string_lossy().replace('\\', "/");
    let dir = fx.dir.path();
    git(dir, &["remote", "add", "origin", &bare]);
    git(dir, &["push", "-q", "origin", "HEAD:main"]);
    git(dir, &["fetch", "-q", "origin"]);
    git(dir, &["checkout", "-q", "-b", "feature"]);
    fx.write("a.txt", "a");
    commit(&fx);
    (fx, remote)
}

/// The hook of Claude Code before it runs `command`.
fn agent(fx: &FixtureRepo, command: &str) -> (Option<i32>, String) {
    let payload = serde_json::json!({
        "tool_name": "Bash",
        "tool_input": { "command": command },
        "cwd": fx.dir.path(),
    });
    piped(
        fx,
        &["hook", "claude", "pre-tool-use"],
        &payload.to_string(),
    )
}

/// `git push`, as git tells its hook about it.
fn git_push(fx: &FixtureRepo) -> (Option<i32>, String) {
    let head = fx.repo.head().unwrap();
    let refs = format!(
        "refs/heads/feature {head} refs/heads/feature {}\n",
        "0".repeat(40)
    );
    piped(fx, &["hook", "git", "pre-push", "origin", "x"], &refs)
}

fn piped(fx: &FixtureRepo, args: &[&str], stdin: &str) -> (Option<i32>, String) {
    let mut cmd = preci(fx, args);
    for name in [
        "CLAUDECODE",
        "CODEX_SANDBOX",
        "CURSOR_AGENT",
        "COPILOT_AGENT",
    ] {
        cmd.env_remove(name);
    }
    let pipe = Stdio::piped;
    let mut child = cmd
        .stdin(pipe())
        .stdout(pipe())
        .stderr(pipe())
        .spawn()
        .unwrap();
    let _ = child.stdin.take().unwrap().write_all(stdin.as_bytes());
    let out = child.wait_with_output().unwrap();
    (out.status.code(), text(&out))
}

#[test]
fn a_push_in_the_background_is_checked_clean_too() {
    let run = needs("only.ignored");
    let (fx, _remote) = pushed(&format!(
        "mode: async\nclean: true\nchecks:\n  test: {{ run: {run} }}\n"
    ));
    fx.write("only.ignored", "x");
    says(&mut preci(&fx, &["run"]), 0);
    for by_git in [true, false] {
        let (code, said) = match by_git {
            true => git_push(&fx),
            false => agent(&fx, "git push origin feature"),
        };
        assert_eq!(code, Some(0), "{said}");
        let at = said.find("run r_").unwrap_or_else(|| panic!("{said}")) + 4;
        let id = said[at..at + 10].to_string();
        let said = says(&mut preci(&fx, &["wait", &id, "--timeout", "2m"]), 1);
        assert!(said.contains("clean copy"), "{said}");
    }
}

#[test]
fn a_pull_request_is_checked_clean_like_a_push() {
    let run = needs("only.ignored");
    for mode in ["block", "async"] {
        let (fx, _remote) = pushed(&format!(
            "mode: {mode}\nclean: true\nchecks:\n  test: {{ run: {run} }}\n"
        ));
        fx.write("only.ignored", "x");
        says(&mut preci(&fx, &["run"]), 0);
        let (code, said) = agent(&fx, "gh pr create --fill");
        if mode == "block" {
            assert_eq!(code, Some(2), "{said}");
            assert!(said.contains("clean copy"), "{said}");
            continue;
        }
        assert_eq!(code, Some(0), "{said}");
        let at = said.find("run r_").unwrap_or_else(|| panic!("{said}")) + 4;
        let id = said[at..at + 10].to_string();
        says(&mut preci(&fx, &["wait", &id, "--timeout", "2m"]), 1);
    }
}

#[test]
fn pass_env_reaches_setup_and_the_checks_once_it_is_on_the_default_branch() {
    let prints = |code: u8| tool(&format!("--print-env, MY_TOKEN, --exit, \"{code}\""));
    let yml = |pass: &str| {
        format!(
            "guard: warn\n{pass}setup: [{}]\nchecks:\n  test: {{ run: {} }}\n",
            prints(0),
            prints(1)
        )
    };
    let run = |fx: &FixtureRepo| {
        let mut cmd = preci(fx, &["run", "--clean", "--fresh"]);
        let said = says(cmd.env("MY_TOKEN", "s3cret"), 1);
        let runs = preci_core::paths::PreciPaths::for_repo(&fx.repo).runs;
        (said, every_log(&runs).matches("MY_TOKEN=s3cret").count())
    };
    let (fx, _remote) = pushed(&yml("pass_env: [MY_TOKEN]\n"));
    let (said, passed) = run(&fx);
    assert_eq!(passed, 2, "setup and the check: {said}");
    assert!(!said.contains("not passed"), "{said}");

    let (fx, _remote) = pushed(&yml(""));
    // No branch can ask for a secret by itself.
    fx.write(
        ".preci.yml",
        &format!("version: 1\n{}", yml("pass_env: [MY_TOKEN]\n")),
    );
    commit(&fx);
    let (said, passed) = run(&fx);
    assert_eq!(passed, 0, "{said}");
    assert!(!said.contains("s3cret"), "{said}");
    assert!(said.contains("`pass_env: [MY_TOKEN]`"), "{said}");
    // What a secret needs is a name, never a value in a file. And nobody knows what GitHub has.
    assert!(
        !said.contains("`env:`") && !said.contains("GitHub"),
        "{said}"
    );
}

/// Only what `setup` made stays in the copy.
#[test]
fn packages_that_a_check_left_behind_are_gone_in_the_next_run() {
    let script = r#"
        const fs = require("fs");
        const had = fs.existsSync("node_modules/x");
        fs.mkdirSync("node_modules", { recursive: true });
        fs.writeFileSync("node_modules/x", "x");
        process.exit(had ? 0 : 1);
    "#;
    let fx = repo("checks:\n  test: { run: [node, t.js] }\n");
    fx.write("t.js", script);
    commit(&fx);
    for args in [
        &["run", "--clean"][..],
        &["run", "--clean"],
        &["verify", "--no-submit"],
    ] {
        fx.write("new.txt", &format!("{args:?}{}", tip(&fx)));
        commit(&fx);
        says(&mut preci(&fx, args), 1);
    }
}

/// Other text for each commit.
fn tip(fx: &FixtureRepo) -> String {
    fx.repo.head().unwrap()
}

#[test]
fn a_push_that_passes_says_nothing_about_open_work() {
    let run = needs("there.txt");
    let (fx, _remote) = pushed(&format!(
        "guard: warn\nclean: true\nchecks:\n  test: {{ run: {run} }}\n"
    ));
    fx.write("there.txt", "x");
    says(&mut preci(&fx, &["run"]), 0);
    commit(&fx);
    fx.write("open.txt", "x");
    let (code, said) = git_push(&fx);
    assert_eq!(code, Some(0), "{said}");
    assert_eq!(said, "", "a passing push");

    git(fx.dir.path(), &["rm", "-q", "--cached", "there.txt"]);
    git(fx.dir.path(), &["commit", "-q", "-m", "without it"]);
    let (code, said) = git_push(&fx);
    assert_eq!(code, Some(1), "{said}");
    assert!(said.contains("not committed: "), "{said}");
    assert!(said.contains("open.txt"), "{said}");
    assert!(
        said.contains("so commit your fix before you push again"),
        "{said}"
    );
}

/// A plain run would have the files and variables that the clean one was asked to leave out.
#[test]
fn the_next_command_stays_in_a_clean_run() {
    let fx = repo("checks:\n  test: { run: [no-such-program-here] }\n");
    for args in [&["run", "--clean"][..], &["run", "--clean", "--agent"]] {
        let said = says(&mut preci(&fx, args), 1);
        assert!(said.contains("preci run --clean --only test"), "{said}");
        assert!(!said.contains("preci run --only"), "{said}");
    }
    let said = says(&mut preci(&fx, &["run", "--agent"]), 1);
    assert!(said.contains("preci run --only test"), "{said}");
}

#[test]
fn the_folders_of_version_managers_are_passed() {
    let names = [
        "RBENV_ROOT",
        "ASDF_DATA_DIR",
        "MISE_DATA_DIR",
        "LD_LIBRARY_PATH",
        "PKG_CONFIG_PATH",
    ];
    let script =
        "for (const n of process.argv.slice(2)) console.log(n, process.env[n]); process.exit(1);";
    let fx = repo(&format!(
        "checks:\n  test: {{ run: [node, t.js, {}] }}\n",
        names.join(", ")
    ));
    fx.write("t.js", script);
    commit(&fx);
    let mut cmd = preci(&fx, &["run", "--clean"]);
    let place = tempfile::tempdir().unwrap();
    for name in names {
        cmd.env(name, place.path());
    }
    says(&mut cmd, 1);
    let log = log(&fx);
    for name in names {
        let wanted = format!("{name} {}", place.path().display());
        assert!(log.contains(&wanted), "{wanted}: {log}");
    }
}

/// Signoff looks for the newest run of the files of a commit. Without them in the report of a failed
/// `setup`, it would find an older pass.
#[test]
fn a_failed_setup_is_a_run_of_these_files() {
    let (fail, ok) = (tool("--exit, \"1\""), tool("--exit, \"0\""));
    let fx = repo(&format!(
        "setup: [{fail}]\nchecks:\n  test: {{ run: {ok} }}\n"
    ));
    let failed = report(&fx, &["--clean"]);
    let head = fx.repo.head().unwrap();
    let tree = fx.repo.tree_of(&head).unwrap().unwrap();
    assert_eq!(failed["tree"], tree.as_str(), "{failed}");
    assert_eq!(failed["clean"], true, "{failed}");
}

// Programs that a config names by a path.

/// The name of a script `tool` for this system.
const TOOL: &str = if cfg!(windows) { "tool.cmd" } else { "tool" };

/// Writes a script to `dir` that leaves a file `ran.ignored` beside itself and ends with `code`.
fn script(dir: &Path, code: i32) {
    std::fs::create_dir_all(dir).unwrap();
    let text = match cfg!(windows) {
        true => format!("@echo x> \"%~dp0ran.ignored\"\r\n@exit /b {code}\r\n"),
        false => format!("#!/bin/sh\necho x > \"$(dirname \"$0\")/ran.ignored\"\nexit {code}\n"),
    };
    write_program(dir.join(TOOL), &text);
}

/// Copies the script in `from` to `node_modules/.bin`, as an install does.
const LINK: &str = r#"
    const fs = require("fs");
    const name = fs.readdirSync("from").find((f) => f.startsWith("tool"));
    fs.mkdirSync("node_modules/.bin", { recursive: true });
    fs.copyFileSync("from/" + name, "node_modules/.bin/" + name);
    fs.chmodSync("node_modules/.bin/" + name, 0o755);
"#;

/// `setup` makes a tool and starts it by its path, and so does the check. The working copy has none,
/// or another one of the same name.
#[test]
fn a_program_named_by_a_path_is_the_one_in_the_clean_copy() {
    for (made, theirs) in [(0, None), (0, Some(1)), (1, Some(0))] {
        let path = format!("[node_modules/.bin/{TOOL}]");
        let again = if made == 0 { &*format!(", {path}") } else { "" };
        let fx = repo(&format!(
            "setup: [[node, link.js]{again}]\nchecks:\n  test: {{ run: {path} }}\n"
        ));
        fx.write("link.js", LINK);
        script(&fx.dir.path().join("from"), made);
        commit(&fx);
        let own = fx.dir.path().join("node_modules").join(".bin");
        if let Some(code) = theirs {
            script(&own, code);
        }
        for args in [&["run", "--clean"][..], &["verify", "--no-submit"]] {
            let out = preci(&fx, args).output().unwrap();
            let said = text(&out);
            assert_eq!(out.status.code(), Some(made), "{theirs:?} {args:?}: {said}");
            assert!(
                !own.join("ran.ignored").exists(),
                "{theirs:?} {args:?}: {said}"
            );
        }
    }
}

/// The folder that preci is started in says nothing about where the check runs.
#[test]
fn a_program_named_by_a_path_is_found_from_a_subfolder() {
    let fx = repo(&format!(
        "checks:\n  top: {{ run: [bin/{TOOL}] }}\n  web: {{ run: [./bin/{TOOL}], cwd: web }}\n"
    ));
    for (dir, code) in [
        ("bin", 0),
        ("web/bin", 0),
        ("sub/bin", 1),
        ("web/web/bin", 1),
    ] {
        script(&fx.dir.path().join(dir), code);
    }
    commit(&fx);
    for from in ["", "sub", "web"] {
        for args in [&["run", "--fresh"][..], &["run", "--clean", "--fresh"]] {
            let mut cmd = preci(&fx, args);
            let said = says(cmd.current_dir(fx.dir.path().join(from)), 0);
            assert!(!said.contains("could not start"), "{from}: {said}");
        }
    }
}

/// Nobody can say that no test is gone when there is nothing to compare with.
#[test]
fn a_test_count_without_a_base_is_not_called_fine() {
    let fx = counted();
    says(&mut preci(&fx, &["run"]), 0);
    on_a_branch(&fx, "3");
    let not = "the number of tests was not compared: the base ";
    for args in [
        &["run", "--clean", "--fresh"][..],
        &["run", "--clean", "--fresh", "--agent"],
    ] {
        let said = says(&mut preci(&fx, args), 0);
        assert!(said.contains(not), "{said}");
        assert!(
            said.contains("Next time you are on it, run `preci run --clean`"),
            "{said}"
        );
    }
    let run = report(&fx, &["--clean", "--fresh"]);
    let said = says(
        &mut preci(&fx, &["explain", run["id"].as_str().unwrap()]),
        0,
    );
    assert!(said.contains("number of tests was not compared"), "{said}");
    assert!(!said.contains("nothing suspicious"), "{said}");

    // Nor is a pass from before that nobody compared.
    let run = report(&fx, &["--clean"]);
    assert_eq!(run["checks"][0]["status"], "cached", "{run}");
    let said = says(
        &mut preci(&fx, &["explain", run["id"].as_str().unwrap()]),
        0,
    );
    assert!(!said.contains("nothing suspicious"), "{said}");

    // Now there is one, and two tests are gone.
    git(fx.dir.path(), &["checkout", "-q", "main"]);
    let on_the_base = says(&mut preci(&fx, &["run", "--clean"]), 0);
    assert!(!on_the_base.contains(not), "{on_the_base}");
    git(fx.dir.path(), &["checkout", "-q", "feature"]);
    let said = says(&mut preci(&fx, &["run", "--clean", "--fresh"]), 2);
    assert!(!said.contains(not), "{said}");
}

/// Whoever asked for a strict guard hears that it could not look. The push goes ahead.
#[test]
fn a_push_says_that_tests_were_not_compared_only_with_a_strict_guard() {
    let check = "{ run: [node, t.js], kind: test, report: { format: junit, path: out/junit.xml } }";
    for guard in ["block", "warn"] {
        let (fx, _remote) = pushed(&format!(
            "guard: {guard}\nclean: true\nchecks:\n  test: {check}\n"
        ));
        fx.write(".gitignore", "out/\n");
        fx.write("t.js", COUNTED);
        fx.write("tests.txt", "5");
        commit(&fx);
        let (code, said) = git_push(&fx);
        assert_eq!(code, Some(0), "{said}");
        let told = said.matches("the number of tests was not compared").count();
        assert_eq!(told, usize::from(guard == "block"), "{guard}: {said}");
        assert!(!said.contains("Next step"), "{said}");
        let lines = said.lines().filter(|l| l.contains("check")).count();
        assert_eq!(lines, told, "one line: {said}");
    }
}

/// `setup` doesn't empty the folder, as `pip install` doesn't.
#[test]
fn what_a_failed_check_left_in_the_packages_is_gone_in_the_next_run() {
    let script = r#"
        const fs = require("fs");
        const had = fs.existsSync("node_modules/x");
        fs.writeFileSync("node_modules/x", "x");
        process.exit(had ? 0 : 1);
    "#;
    let fx = repo("setup: [[node, mk.js]]\nchecks:\n  test: { run: [node, t.js] }\n");
    fx.write(
        "mk.js",
        "require('fs').mkdirSync('node_modules/there', { recursive: true });",
    );
    fx.write("t.js", script);
    commit(&fx);
    for args in [
        &["run", "--clean"][..],
        &["run", "--clean"],
        &["verify", "--no-submit"],
        &["verify", "--no-submit"],
    ] {
        says(&mut preci(&fx, args), 1);
    }
}

/// `setup` goes to a folder first, and names the file from there.
#[test]
fn a_file_that_setup_names_from_another_folder_counts() {
    let run = needs("node_modules/there");
    let fx = repo(&format!(
        "setup: [[bash, -c, \"cd tools && node s.js\"]]\nchecks:\n  test: {{ run: {run}, paths: [t.js] }}\n"
    ));
    let make = |last: &str| {
        let text = format!(
            "const fs = require('fs'); const dir = '../node_modules/there'; fs.rmSync(dir, {{ recursive: true, force: true }}); {last}"
        );
        fx.write("tools/s.js", &text);
    };
    make("fs.mkdirSync(dir, { recursive: true });");
    fx.write("t.js", "1");
    commit(&fx);
    git(fx.dir.path(), &["checkout", "-q", "-b", "feature"]);
    fx.write("t.js", "2");
    commit(&fx);
    says(&mut preci(&fx, &["run", "--clean"]), 0);
    make("");
    commit(&fx);
    says(&mut preci(&fx, &["run", "--clean"]), 1);
}

/// The first `.preci.yml` of a repo is on a branch, and a push takes its checks from there.
#[test]
fn a_push_of_the_first_config_passes_no_variable() {
    let (fx, _remote) = pushed("checks: {}\n");
    let dir = fx.dir.path();
    git(dir, &["checkout", "-q", "--orphan", "empty"]);
    git(dir, &["rm", "-rfq", "."]);
    git(dir, &["commit", "-q", "--allow-empty", "-m", "nothing yet"]);
    git(dir, &["push", "-q", "-f", "origin", "HEAD:main"]);
    git(dir, &["fetch", "-q", "origin"]);
    git(dir, &["checkout", "-q", "-b", "first"]);
    let run = tool("--print-env, MY_TOKEN, --exit, \"0\"");
    fx.write(
        ".preci.yml",
        &format!(
            "version: 1\nclean: true\npass_env: [MY_TOKEN]\nchecks:\n  test: {{ run: {run} }}\n"
        ),
    );
    commit(&fx);
    let mut cmd = preci(&fx, &["run", "--for-push", "--approved"]);
    says(cmd.env("MY_TOKEN", "s3cret"), 0);
    let log = log(&fx);
    assert!(
        log.contains("MY_TOKEN=") && !log.contains("s3cret"),
        "{log}"
    );
}

#[test]
fn an_agent_reads_the_whole_way_out_for_a_long_name() {
    let name = "GH_PACKAGES_TOKEN_OF_THE_BUILD_TEAM";
    let run = tool(&format!("--print-env, {name}, --exit, \"1\""));
    let fx = repo(&format!(
        "checks:\n  test-of-the-web-app: {{ run: {run} }}\n"
    ));
    let mut cmd = preci(&fx, &["run", "--clean", "--agent"]);
    let said = says(cmd.env(name, "s3cret"), 1);
    let way = format!("put `pass_env: [{name}]` on the default branch");
    assert!(said.contains(&way), "{said}");
}

/// On Windows the main thread has 1 MB of stack, and preci once came 45 KB close to it. This copy of the
/// debug build has 768 KB. It needed less than 512 KB when this test was written.
#[cfg(windows)]
#[test]
fn a_failing_clean_run_stays_far_from_the_end_of_the_stack() {
    let mut exe = std::fs::read(preci_testkit::preci_exe()).unwrap();
    let number = |at: usize| u32::from_le_bytes(exe[at..at + 4].try_into().unwrap());
    // `SizeOfStackReserve` in the header of a 64-bit program.
    let at = number(0x3c) as usize + 24 + 72;
    assert_eq!(number(at), 1024 * 1024);
    exe[at..at + 4].copy_from_slice(&(768u32 * 1024).to_le_bytes());
    let place = tempfile::tempdir().unwrap();
    let small = place.path().join("preci.exe");
    std::fs::write(&small, exe).unwrap();

    let fx =
        repo("setup: [[git, --version]]\nchecks:\n  test: { run: [node, t.js], kind: test }\n");
    fx.write("t.js", "console.log('x failed'); process.exit(1);");
    commit(&fx);
    let mut cmd = sandboxed(&small);
    cmd.current_dir(fx.dir.path()).args(["run", "--clean"]);
    let said = says(&mut cmd, 1);
    assert!(said.contains("1 of 1 check failed"), "{said}");
}

/// An absolute `cwd` leads to the working copy, which has a file that the commit doesn't.
#[test]
fn a_check_with_a_folder_outside_of_the_copy_does_not_run() {
    let run = needs("local.txt");
    let fx = repo("checks: {}\n");
    let there = fx.dir.path().to_string_lossy().replace('\\', "/");
    fx.write(
        ".preci.yml",
        &format!("version: 1\nchecks:\n  test: {{ run: {run}, cwd: \"{there}\" }}\n"),
    );
    fx.write(".gitignore", "local.txt\n");
    commit(&fx);
    fx.write("local.txt", "x");
    for args in [&["run", "--clean"][..], &["verify", "--no-submit"]] {
        let said = says(&mut preci(&fx, args), 1);
        assert!(said.contains("is not in the copy of the commit"), "{said}");
    }
    says(&mut preci(&fx, &["run"]), 0);
}

/// Another git than the one of the person would check out a submodule with other line endings.
#[test]
fn setup_uses_the_git_settings_that_the_person_chose() {
    let fx = repo(&format!(
        "setup: [[git, config, --get, some.name]]\nchecks:\n  test: {{ run: {} }}\n",
        tool("--exit, \"0\"")
    ));
    let place = tempfile::tempdir().unwrap();
    let file = place.path().join("gitconfig");
    std::fs::write(&file, "[some]\n\tname = value\n").unwrap();
    for args in [&["run", "--clean"][..], &["verify", "--no-submit"]] {
        says(preci(&fx, args).env("GIT_CONFIG_GLOBAL", &file), 0);
    }
}

/// `setup` checks the submodule out, and preci compares its files afterwards.
#[test]
fn a_submodule_has_the_line_ends_that_the_person_chose() {
    let lib = fixture("empty");
    lib.write("lib.js", "process.exit(0)\n");
    commit(&lib);
    let fx = repo(
        "setup: [[git, -c, protocol.file.allow=always, submodule, update, --init]]\nchecks:\n  test: { run: [node, lib/lib.js] }\n",
    );
    let url = lib.dir.path().to_string_lossy().replace('\\', "/");
    let allow = "protocol.file.allow=always";
    git(
        fx.dir.path(),
        &["-c", allow, "submodule", "add", "-q", &url, "lib"],
    );
    commit(&fx);
    let place = tempfile::tempdir().unwrap();
    for (crlf, name) in [(true, "a"), (false, "b")] {
        let file = place.path().join(name);
        std::fs::write(&file, format!("[core]\n\tautocrlf = {crlf}\n")).unwrap();
        for args in [
            &["run", "--clean", "--fresh"][..],
            &["verify", "--no-submit", "--fresh"],
        ] {
            let mut cmd = preci(&fx, args);
            cmd.env("GIT_CONFIG_GLOBAL", &file)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_ALLOW_PROTOCOL", "file");
            says(&mut cmd, 0);
        }
    }
}

/// Packages that are links, as npm makes them for `file:` dependencies: junctions on Windows. What they
/// lead to belongs to the commit, or to the person.
#[test]
fn deleting_packages_leaves_alone_what_a_link_leads_to() {
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join("mine"), "x").unwrap();
    let theirs = outside.path().to_string_lossy().replace('\\', "/");
    let link = r#"
        const fs = require("fs"), path = require("path");
        const link = (to, from) => {
            fs.mkdirSync(path.dirname(from), { recursive: true });
            fs.rmSync(from, { recursive: true, force: true });
            for (const [kind, end] of [["junction", ""], ["dir", "-dir"]])
                try { fs.symlinkSync(path.resolve(to), from + end, kind); }
                catch (e) { if (e.code !== "EPERM" && e.code !== "EEXIST") throw e; }
        };
        for (const dir of ["node_modules", "left"]) {
            link("tools/pkg", dir + "/pkg");
            link("OUTSIDE", dir + "/outside");
        }
        link("tools/pkg", "top");
        link("OUTSIDE", "top-outside");
    "#;
    let fx = repo(
        "setup: [[node, link.js]]\nchecks:\n  test: { run: [node, t.js] }\n  links: { run: [node, link.js] }\n",
    );
    fx.write("link.js", &link.replace("OUTSIDE", &theirs));
    fx.write("tools/pkg/index.js", "x\n");
    for code in [0, 1, 0, 0] {
        let n = std::fs::read_to_string(fx.dir.path().join("t.js")).map_or(0, |t| t.len());
        let pad = "/".repeat(n + 2);
        fx.write(
            "t.js",
            &format!(
                "require('fs').readFileSync('tools/pkg/index.js'); process.exit({code}); {pad}"
            ),
        );
        commit(&fx);
        for args in [
            &["run", "--clean"][..],
            &["run", "--clean"],
            &["verify", "--no-submit"],
            &["verify", "--no-submit"],
        ] {
            let said = says(&mut preci(&fx, args), code);
            assert!(!said.contains("changed while"), "{said}");
            assert!(outside.path().join("mine").exists(), "{args:?}: {said}");
        }
    }
    says(&mut preci(&fx, &["clean"]), 0);
    assert!(outside.path().join("mine").exists());
    assert!(fx.dir.path().join("tools/pkg/index.js").exists());
}

// A pass that comes from the cache.

/// Five tests on `main`, whose count is known for a plain and a clean run, and a branch with `tests`.
fn counted_base(tests: &str) -> FixtureRepo {
    let fx = counted();
    git(fx.dir.path(), &["checkout", "-q", "main"]);
    says(&mut preci(&fx, &["run"]), 0);
    says(&mut preci(&fx, &["run", "--clean"]), 0);
    on_a_branch(&fx, tests);
    fx
}

#[test]
fn lost_tests_are_still_found_when_the_same_run_is_repeated() {
    for how in [&[][..], &["--clean"]] {
        let fx = counted_base("3");
        for (try_, status) in ["passed", "cached", "cached"].iter().enumerate() {
            let run = report(&fx, how);
            assert_eq!(run["checks"][0]["status"], *status, "{run}");
            assert_eq!(run["checks"][0]["tests_run"], 3, "{run}");
            assert!(drops(&run), "{how:?}, run {try_}: {run}");
            says(&mut preci(&fx, &[&["run"], how].concat()), 2);
        }
        let run = report(&fx, how);
        let said = says(
            &mut preci(&fx, &["explain", run["id"].as_str().unwrap()]),
            0,
        );
        assert!(!said.contains("nothing suspicious"), "{said}");
    }
}

#[test]
fn a_push_stays_blocked_when_it_is_repeated() {
    push_fewer_tests_twice("block");
}

#[test]
fn a_push_is_still_warned_about_when_it_is_repeated() {
    push_fewer_tests_twice("warn");
}

fn push_fewer_tests_twice(guard: &str) {
    let check = "{ run: [node, t.js], kind: test, report: { format: junit, path: out/junit.xml } }";
    for clean in [true, false] {
        {
            let (fx, _remote) = pushed(&format!(
                "guard: {guard}\nclean: {clean}\nchecks:\n  test: {check}\n"
            ));
            let dir = fx.dir.path();
            fx.write(".gitignore", "out/\n");
            fx.write("t.js", COUNTED);
            fx.write("tests.txt", "5");
            commit(&fx);
            git(dir, &["push", "-q", "--no-verify", "origin", "HEAD:main"]);
            git(dir, &["fetch", "-q", "origin"]);
            let how: &[&str] = if clean { &["run", "--clean"] } else { &["run"] };
            says(&mut preci(&fx, how), 0);
            git(dir, &["checkout", "-q", "-b", "fewer"]);
            fx.write("tests.txt", "3");
            commit(&fx);
            for try_ in 0..2 {
                // `warn` lets the first one through, so the second one starts from another branch.
                git(dir, &["checkout", "-q", "-B", &format!("fewer{try_}")]);
                let (code, said) = git_push(&fx);
                let let_through = code == Some(0);
                assert_eq!(let_through, guard == "warn", "{clean} {try_}: {said}");
                assert!(said.contains("test count 5 → 3"), "{clean} {try_}: {said}");
            }
        }
    }
}

/// After a merge the base often has the files that the branch was just checked with.
#[test]
fn a_cached_run_of_the_base_has_its_count() {
    for how in [&[][..], &["--clean"]] {
        let fx = counted();
        git(fx.dir.path(), &["checkout", "-q", "main"]);
        for status in ["passed", "cached"] {
            let run = report(&fx, how);
            assert_eq!(run["checks"][0]["status"], status, "{run}");
        }
        on_a_branch(&fx, "3");
        let run = report(&fx, how);
        assert!(drops(&run), "{how:?}: {run}");
        assert_eq!(run["tests_not_compared"], Value::Null, "{run}");
    }
}

#[test]
fn an_approved_drop_stays_approved_in_a_cached_run() {
    let fx = counted_base("3");
    let first = report(&fx, &[]);
    let flags =
        serde_json::from_value::<Vec<preci_core::report::GuardFlag>>(first["guard"].clone())
            .unwrap();
    let paths = preci_core::paths::PreciPaths::for_repo(&fx.repo);
    // What `preci approve` writes, once a person said yes.
    let meta = paths
        .runs
        .join(first["id"].as_str().unwrap())
        .join("meta.json");
    let meta: Value = serde_json::from_slice(&std::fs::read(meta).unwrap()).unwrap();
    let hash = meta["input_hash"].as_str().unwrap();
    let file = paths.state.join("approvals").join(format!("{hash}.json"));
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    let approval = serde_json::json!({
        "input_hash": hash, "run": first["id"], "approved_at": "2026-12-26T00:00:00Z", "flags": flags,
    });
    std::fs::write(file, approval.to_string()).unwrap();
    let second = report(&fx, &[]);
    assert_eq!(second["checks"][0]["status"], "cached", "{second}");
    assert!(!drops(&second), "{second}");
    assert!(
        second["approved"].to_string().contains("test_count_drop"),
        "{second}"
    );
}

/// preci 0.1.0 wrote only the name of the check.
#[test]
fn a_pass_without_a_word_about_its_tests_is_run_again() {
    let fx = counted_base("3");
    report(&fx, &[]);
    let passes = preci_core::paths::PreciPaths::for_repo(&fx.repo)
        .cache
        .join("pass");
    for pass in std::fs::read_dir(passes).unwrap().flatten() {
        std::fs::write(pass.path(), "test").unwrap();
    }
    let run = report(&fx, &[]);
    assert_eq!(run["checks"][0]["status"], "passed", "{run}");
    assert!(drops(&run), "{run}");
}

/// The check writes no report any more, so nobody can count its tests. Also not the second time.
#[test]
fn tests_that_nobody_can_count_any_more_are_still_told_in_a_cached_run() {
    let fx = counted_base("5");
    fx.write("t.js", "process.exit(0)");
    commit(&fx);
    for status in ["passed", "cached"] {
        let run = report(&fx, &[]);
        assert_eq!(run["checks"][0]["status"], status, "{run}");
        let told = run
            .to_string()
            .contains("the tests of `test` weren't counted");
        assert!(told, "{status}: {run}");
    }
}

/// A check whose tests nobody can count, on both sides, says nothing about the other one.
#[test]
fn a_check_without_a_count_does_not_hide_the_lost_tests_of_another() {
    let fx = counted();
    let yml = std::fs::read_to_string(fx.dir.path().join(".preci.yml")).unwrap();
    let silent = "  silent: { run: [node, --version], kind: test }\n";
    fx.write(".preci.yml", &format!("{yml}{silent}"));
    commit(&fx);
    says(&mut preci(&fx, &["run"]), 0);
    on_a_branch(&fx, "3");
    for _ in 0..2 {
        let run = report(&fx, &[]);
        assert!(drops(&run), "{run}");
    }
}

/// Tests that are deleted on `main` itself, before a commit.
#[test]
fn a_run_with_open_changes_is_no_run_of_the_base() {
    let fx = counted();
    git(fx.dir.path(), &["checkout", "-q", "main"]);
    says(&mut preci(&fx, &["run"]), 0);
    fx.write("tests.txt", "3");
    for _ in 0..3 {
        let run = report(&fx, &["--fresh"]);
        assert!(drops(&run), "{run}");
    }
}

/// `safe.directory`, for example. git refuses to start when one of them is missing.
#[test]
fn git_settings_that_name_the_working_copy_reach_setup_whole() {
    let fx = repo(&format!(
        "setup: [[git, status]]\nchecks:\n  test: {{ run: {} }}\n",
        tool("--exit, \"0\"")
    ));
    for args in [&["run", "--clean"][..], &["verify", "--no-submit"]] {
        let mut cmd = preci(&fx, args);
        cmd.env("GIT_CONFIG_COUNT", "1")
            .env("GIT_CONFIG_KEY_0", "safe.directory")
            .env("GIT_CONFIG_VALUE_0", fx.dir.path());
        says(&mut cmd, 0);
    }
}

/// Each run has another `setup`, and so a copy of its own.
#[test]
fn red_runs_do_not_pile_up_copies() {
    let fx = repo("checks: {}\n");
    let mut copies = Vec::new();
    let mut mine = None;
    for n in 0..5 {
        let run = tool("--exit, \"1\"");
        fx.write(
            ".preci.yml",
            &format!(
                "version: 1\nsetup: [[node, -e, \"{n}\"]]\nchecks:\n  test: {{ run: {run} }}\n"
            ),
        );
        commit(&fx);
        says(&mut preci(&fx, &["run", "--clean", "--approved"]), 1);
        let list = sandboxed("git")
            .current_dir(fx.dir.path())
            .args(["worktree", "list"])
            .output()
            .unwrap();
        copies.push(text(&list).lines().count() - 1);
        // Somebody else's folder beside them, older than all but the first.
        mine.get_or_insert_with(|| {
            let list = text(&list);
            let copy = list.lines().nth(1).unwrap().split("  ").next().unwrap();
            let mine = Path::new(copy).with_file_name("mine");
            std::fs::create_dir(&mine).unwrap();
            mine
        });
    }
    assert!(mine.unwrap().exists());
    assert_eq!(copies, [1, 2, 2, 2, 2]);
}

/// Without a default branch no name in `pass_env` counts.
#[test]
fn a_repo_without_a_default_branch_is_told_why_no_variable_is_passed() {
    let run = tool("--print-env, MY_TOKEN, --exit, \"1\"");
    let fx = repo(&format!(
        "pass_env: [MY_TOKEN]\nchecks:\n  test: {{ run: {run} }}\n"
    ));
    git(fx.dir.path(), &["branch", "-m", "main", "trunk"]);
    let mut cmd = preci(&fx, &["run", "--clean", "--agent"]);
    let said = says(cmd.env("MY_TOKEN", "s3cret"), 1);
    assert!(
        said.contains("preci finds no default branch: no origin/HEAD, main or master"),
        "{said}"
    );
    assert!(!said.contains("put `pass_env"), "{said}");
}

/// Clean copies lie deep, and Windows has a limit for the path of a program.
#[cfg(windows)]
#[test]
fn a_program_with_a_long_path_starts() {
    let deep = format!("node_modules/{}/{}", "a".repeat(120), "b".repeat(120));
    let fx = repo(&format!(
        "checks:\n  exe: {{ run: [{deep}/x.exe, --exit, \"0\"] }}\n  bare: {{ run: [{deep}/../{0}/x, --exit, \"0\"] }}\n",
        "b".repeat(120)
    ));
    let root = fx.dir.path().to_string_lossy().into_owned();
    let folder = format!(r"\\?\{root}\{}", deep.replace('/', "\\"));
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::copy(fake_tool_path(), format!(r"{folder}\x.exe")).unwrap();
    says(&mut preci(&fx, &["run"]), 0);
}

// Which runs count as one of the base, and for which checks.

/// `main` with five tests in `test`, a check `lint`, and `second`, whose tests can be counted once
/// there is a `second.txt`. The files of `docs` belong to no check.
fn with_more_checks() -> FixtureRepo {
    let fx = counted();
    let dir = fx.dir.path();
    let yml = std::fs::read_to_string(dir.join(".preci.yml")).unwrap();
    let more = "  lint: { run: [node, --version] }\n  second: { run: [node, second.js], kind: test, report: { format: junit, path: out/second.xml } }\n";
    fx.write(".preci.yml", &format!("{yml}{more}"));
    let second = COUNTED
        .replace("tests.txt", "second.txt")
        .replace("junit.xml", "second.xml");
    fx.write(
        "second.js",
        &format!("if (require('fs').existsSync('second.txt')) {{ {second} }}"),
    );
    fx.write("docs/a.md", "a");
    fx.write("lines.txt", "a\r\nb\r\n");
    commit(&fx);
    fx
}

/// `prepare` is what a person has on `main`, or did there, that takes no test away from the commit.
/// `after` are the arguments of one more run there.
#[track_caller]
fn still_finds_lost_tests(prepare: impl Fn(&FixtureRepo), after: Option<&[&str]>) {
    let fx = with_more_checks();
    let dir = fx.dir.path();
    git(dir, &["checkout", "-q", "main"]);
    prepare(&fx);
    says(&mut preci(&fx, &["run"]), 0);
    if let Some(args) = after {
        says(&mut preci(&fx, args), 0);
    }
    git(dir, &["checkout", "-qf", "-B", "feature", "main"]);
    fx.write("tests.txt", "3");
    git(dir, &["commit", "-qam", "fewer"]);
    for _ in 0..2 {
        let said = says(&mut preci(&fx, &["run"]), 2);
        assert!(said.contains("test count 5 → 3"), "{said}");
    }
}

fn one_more_commit(fx: &FixtureRepo) {
    let args = ["commit", "-q", "--allow-empty", "-m", "more"];
    git(fx.dir.path(), &args);
}

#[test]
fn a_run_of_the_base_counts_with_an_untracked_file() {
    still_finds_lost_tests(|fx| fx.write("notes.txt", "x"), None);
}

#[test]
fn a_run_of_the_base_counts_with_a_report_that_nobody_ignores() {
    let prepare = |fx: &FixtureRepo| {
        fx.write(".gitignore", "");
        git(fx.dir.path(), &["commit", "-qam", "ignore nothing"]);
        says(&mut preci(fx, &["run"]), 0);
        one_more_commit(fx);
    };
    still_finds_lost_tests(prepare, None);
}

#[test]
fn a_run_of_the_base_counts_with_a_report_that_somebody_committed() {
    let prepare = |fx: &FixtureRepo| {
        fx.write(".gitignore", "");
        fx.write("out/junit.xml", "<testsuite/>");
        commit(fx);
        // Only from the second run on, preci knows that the check writes it.
        says(&mut preci(fx, &["run"]), 1);
        one_more_commit(fx);
    };
    still_finds_lost_tests(prepare, None);
}

#[test]
fn a_run_of_the_base_counts_in_a_sparse_checkout() {
    let prepare = |fx: &FixtureRepo| {
        let set = ["sparse-checkout", "set", "--no-cone", "/*", "!/docs/"];
        git(fx.dir.path(), &set);
        assert!(!fx.dir.path().join("docs/a.md").exists());
    };
    still_finds_lost_tests(prepare, None);
}

/// git names such a file as changed for good, although nobody touched it.
#[test]
fn a_run_of_the_base_counts_with_line_ends_that_git_would_write_in_another_way() {
    let prepare = |fx: &FixtureRepo| {
        fx.write(".gitattributes", "lines.txt text\n");
        git(fx.dir.path(), &["add", ".gitattributes"]);
        git(fx.dir.path(), &["commit", "-qm", "attributes"]);
        fx.write("lines.txt", "a\r\nb\r\n");
        assert_eq!(fx.repo.changed_files("HEAD").unwrap(), ["lines.txt"]);
    };
    still_finds_lost_tests(prepare, None);
}

/// The two tests are gone on `main` too, only not committed there.
#[test]
fn a_run_of_the_base_with_an_edit_does_not_count_without_the_guard() {
    let fx = counted();
    git(fx.dir.path(), &["checkout", "-q", "main"]);
    says(&mut preci(&fx, &["remove", "guard"]), 0);
    fx.write("tests.txt", "3");
    let base = report(&fx, &[]);
    says(&mut preci(&fx, &["add", "guard"]), 0);
    git(fx.dir.path(), &["checkout", "-q", "--", "tests.txt"]);
    on_a_branch(&fx, "3");
    let run = report(&fx, &[]);
    let why = run["tests_not_compared"].as_str().unwrap_or("nothing");
    assert!(
        why.contains("files were edited in each run"),
        "{why}: {run}"
    );
    assert_eq!(base["open_changes"]["edited"], true, "{base}");
}

#[test]
fn a_run_of_the_base_without_the_guard_still_counts() {
    let fx = counted();
    let dir = fx.dir.path();
    git(dir, &["checkout", "-q", "main"]);
    git(dir, &["config", "core.autocrlf", "false"]);
    fx.write("lines.txt", "a\r\nb\r\n");
    commit(&fx);
    fx.write(".gitattributes", "lines.txt text\n");
    git(dir, &["add", ".gitattributes"]);
    git(dir, &["commit", "-qm", "attributes"]);
    fx.write("lines.txt", "a\r\nb\r\n");
    assert_eq!(fx.repo.changed_files("HEAD").unwrap(), ["lines.txt"]);
    says(&mut preci(&fx, &["remove", "guard"]), 0);
    let base = report(&fx, &[]);
    assert_eq!(base["open_changes"]["edited"], false, "{base}");
    says(&mut preci(&fx, &["add", "guard"]), 0);
    git(dir, &["checkout", "-qf", "-B", "feature", "main"]);
    fx.write("tests.txt", "3");
    git(dir, &["commit", "-qam", "fewer"]);
    let said = says(&mut preci(&fx, &["run"]), 2);
    assert!(said.contains("test count 5 → 3"), "{said}");
}

#[test]
fn a_later_run_of_one_check_on_the_base_hides_no_count() {
    still_finds_lost_tests(|_| {}, Some(&["run", "--only", "lint"]));
}

/// The tests of `second` can be counted for the first time.
#[test]
fn a_check_with_its_first_count_hides_no_lost_tests_of_another() {
    let fx = with_more_checks();
    git(fx.dir.path(), &["checkout", "-q", "main"]);
    says(&mut preci(&fx, &["run"]), 0);
    on_a_branch(&fx, "3");
    fx.write("second.txt", "9");
    commit(&fx);
    for _ in 0..2 {
        let run = report(&fx, &[]);
        assert!(
            run["guard"].to_string().contains("test count 5 → 3"),
            "{run}"
        );
        let why = run["tests_not_compared"].as_str().unwrap();
        assert!(
            why.contains("the tests of `second` were not compared"),
            "{why}"
        );
        assert!(why.contains("has no count for `second`"), "{why}");
    }
}

/// Only `lint` ran on the base, and a check is new on the branch.
#[test]
fn a_check_that_never_ran_on_the_base_is_named() {
    let fx = with_more_checks();
    git(fx.dir.path(), &["checkout", "-q", "main"]);
    says(&mut preci(&fx, &["run", "--only", "lint"]), 0);
    on_a_branch(&fx, "3");
    let yml = std::fs::read_to_string(fx.dir.path().join(".preci.yml")).unwrap();
    let new = "  new: { run: [node, t.js], kind: test, report: { format: junit, path: out/junit.xml }, depends_on: [test] }\n";
    fx.write(".preci.yml", &format!("{yml}{new}"));
    commit(&fx);
    let run = report(&fx, &[]);
    let why = run["tests_not_compared"].as_str().unwrap();
    for word in [
        "has no check `new`",
        "had `test`. Next time you are on it, run `preci run`",
    ] {
        assert!(why.contains(word), "{why}");
    }
}

/// Each of these takes tests away on `main` without a commit, some where git doesn't look.
#[test]
fn an_edit_on_the_base_is_seen_however_it_is_hidden() {
    type Edit = fn(&FixtureRepo);
    let cases: [(&str, Edit); 5] = [
        ("staged", |fx| {
            fx.write("tests.txt", "3");
            git(fx.dir.path(), &["add", "tests.txt"]);
        }),
        ("deleted", |fx| {
            std::fs::remove_file(fx.dir.path().join("docs/a.md")).unwrap();
        }),
        ("assume-unchanged", |fx| {
            git(
                fx.dir.path(),
                &["update-index", "--assume-unchanged", "tests.txt"],
            );
            fx.write("tests.txt", "3");
        }),
        ("skip-worktree", |fx| {
            git(
                fx.dir.path(),
                &["update-index", "--skip-worktree", "tests.txt"],
            );
            fx.write("tests.txt", "3");
        }),
        ("skip-worktree and deleted", |fx| {
            git(
                fx.dir.path(),
                &["update-index", "--skip-worktree", "docs/a.md"],
            );
            std::fs::remove_file(fx.dir.path().join("docs/a.md")).unwrap();
        }),
    ];
    for (what, edit) in cases {
        let fx = with_more_checks();
        git(fx.dir.path(), &["checkout", "-q", "main"]);
        edit(&fx);
        let first = report(&fx, &[]);
        assert_eq!(first["open_changes"]["edited"], true, "{what}: {first}");
        let second = report(&fx, &["--fresh"]);
        let why = second["tests_not_compared"].as_str().unwrap_or_default();
        assert!(
            why.contains("files were edited in each run"),
            "{what}: {second}"
        );
    }
}

#[test]
fn a_submodule_at_another_commit_is_an_edit_of_the_base() {
    let other = repo("checks: {}\n");
    let fx = with_more_checks();
    let dir = fx.dir.path();
    git(dir, &["checkout", "-q", "main"]);
    let from = other.dir.path().to_string_lossy().replace('\\', "/");
    let add = [
        "-c",
        "protocol.file.allow=always",
        "submodule",
        "add",
        "-q",
        &from,
        "sub",
    ];
    git(dir, &add);
    commit(&fx);
    assert_eq!(report(&fx, &[])["open_changes"]["edited"], false);
    std::fs::write(dir.join("sub/new.txt"), "x").unwrap();
    assert_eq!(report(&fx, &[])["open_changes"]["edited"], false);
    git(&dir.join("sub"), &["add", "-A"]);
    git(&dir.join("sub"), &["commit", "-qm", "more"]);
    assert_eq!(report(&fx, &[])["open_changes"]["edited"], true);
}

/// Reports saved before preci noted what was edited. One with other files than the commit counts as it
/// always did: nobody knows whether they were only new ones.
#[test]
fn a_run_of_the_base_from_an_older_preci_still_counts() {
    for same_files in [true, false] {
        let fx = counted();
        git(fx.dir.path(), &["checkout", "-q", "main"]);
        let id = report(&fx, &[])["id"].as_str().unwrap().to_string();
        let db = preci_core::paths::PreciPaths::for_repo(&fx.repo).index_db;
        let index = preci_index::Index::open(&db).unwrap();
        let mut old = index.report(&id).unwrap().unwrap();
        old.open_changes = None;
        if !same_files {
            old.tree = Some("0".repeat(40));
        }
        index.save_report(&old).unwrap();
        assert_eq!(index.report(&id).unwrap().unwrap().open_changes, None);
        drop(index);
        on_a_branch(&fx, "3");
        let run = report(&fx, &[]);
        assert!(drops(&run), "{same_files}");
        let said = run["guard"].to_string();
        let unsure = "preci can't tell whether files were edited there";
        assert_eq!(said.contains(unsure), !same_files, "{said}");
        assert!(!said.contains("not committed"), "{said}");
    }
}

/// The count depends on something that no file says, so the pass from before keeps the old one.
#[test]
fn a_cached_count_that_is_too_low_names_the_way_out() {
    let check = "{ run: [node, t.js], kind: test, report: { format: junit, path: out/junit.xml } }";
    for clean in [false, true] {
        let (fx, _remote) = pushed(&format!(
            "guard: block\nclean: {clean}\npass_env: [MY_DB]\nchecks:\n  test: {check}\n"
        ));
        let dir = fx.dir.path();
        fx.write(".gitignore", "out/\n");
        fx.write("t.js", COUNTED);
        fx.write("tests.txt", "5");
        commit(&fx);
        git(dir, &["push", "-q", "--no-verify", "origin", "HEAD:main"]);
        git(dir, &["fetch", "-q", "origin"]);
        let how: &[&str] = if clean { &["run", "--clean"] } else { &["run"] };
        let with = |args: &[&str], code| says(preci(&fx, args).env("MY_DB", "x"), code);
        with(how, 0);
        git(dir, &["checkout", "-q", "-b", "other"]);
        fx.write("more.txt", "x");
        commit(&fx);
        let way_out = format!("`preci {} --fresh`", how.join(" "));
        let first = says(&mut preci(&fx, how), 2);
        assert!(!first.contains("--fresh"), "{first}");
        for args in [how, &[how, &["--agent"]].concat()] {
            let said = with(args, 2);
            assert!(said.contains(&way_out), "{said}");
        }
        let (code, said) = git_push(&fx);
        assert_eq!(code, Some(1), "{said}");
        assert!(said.contains(&way_out), "{said}");
        let run = report(&fx, &how[1..]);
        let explained = says(
            &mut preci(&fx, &["explain", run["id"].as_str().unwrap()]),
            0,
        );
        assert!(explained.contains(&way_out), "{explained}");
        with(&[how, &["--fresh"]].concat(), 0);
        let (code, said) = git_push(&fx);
        assert_eq!(code, Some(0), "{said}");
    }
}

/// Two tests in a file that was never committed, or that came with one.
#[test]
fn tests_that_only_the_folder_of_the_base_had_are_explained() {
    let fx = counted();
    fx.write(
        "t.js",
        &COUNTED.replace(
            "process.env.MY_DB ? 2 : 1",
            "fs.existsSync('own.txt') ? 2 : 1",
        ),
    );
    commit(&fx);
    git(fx.dir.path(), &["checkout", "-qB", "main"]);
    fx.write("own.txt", "x");
    says(&mut preci(&fx, &["run"]), 0);
    std::fs::remove_file(fx.dir.path().join("own.txt")).unwrap();
    on_a_branch(&fx, "5");
    let said = says(&mut preci(&fx, &["run"]), 2);
    assert!(said.contains("test count 10 → 5"), "{said}");
    assert!(
        said.contains("run `preci run` there without them"),
        "{said}"
    );
    assert!(!said.contains("new commit"), "{said}");
    // What it says helps.
    git(fx.dir.path(), &["checkout", "-q", "main"]);
    says(&mut preci(&fx, &["run"]), 0);
    git(fx.dir.path(), &["checkout", "-q", "feature"]);
    says(&mut preci(&fx, &["run"]), 0);
}

// Which of several runs of the base has the number of tests.

/// [`COUNTED`] with two tests fewer where `gone` is true, and a failure with three tests where there
/// is a `stop.ignored`.
fn counted_with(gone: &str) -> FixtureRepo {
    let fx = counted();
    let two = format!(" - (({gone}) ? 2 : 0);\nconst stop = fs.existsSync('stop.ignored');");
    let script = COUNTED
        .replace(" * (process.env.MY_DB ? 2 : 1);", &two)
        .replace("length: n", "length: stop ? 3 : n");
    fx.write("t.js", &format!("{script}if (stop) process.exit(1);"));
    fx.write(".gitignore", "out/\n*.ignored\n");
    fx.write("docs/a.md", "a");
    commit(&fx);
    git(fx.dir.path(), &["checkout", "-qB", "main"]);
    fx
}

/// `main` has five tests and the branch three.
#[track_caller]
fn finds_two_lost_tests(fx: &FixtureRepo) -> String {
    on_a_branch(fx, "3");
    let said = says(&mut preci(fx, &["run"]), 2);
    assert!(said.contains("test count 5 → 3"), "{said}");
    said
}

#[test]
fn a_new_file_on_the_base_that_leaves_tests_out_hides_no_lost_tests() {
    let fx = counted_with("fs.existsSync('fewer.txt')");
    let first = report(&fx, &[]);
    fx.write("fewer.txt", "x");
    assert_eq!(report(&fx, &[])["checks"][0]["tests_run"], 3);
    std::fs::remove_file(fx.dir.path().join("fewer.txt")).unwrap();
    let said = finds_two_lost_tests(&fx);
    let run = first["id"].as_str().unwrap();
    assert!(
        said.contains(&format!("run {run} of the base had 5 in `test`")),
        "{said}"
    );
}

#[test]
fn another_worktree_of_the_base_hides_no_lost_tests() {
    let fx = counted_with("fs.existsSync('fewer.txt')");
    says(&mut preci(&fx, &["run"]), 0);
    let other = tempfile::tempdir().unwrap();
    let there = other.path().join("w");
    let path = there.to_string_lossy();
    git(
        fx.dir.path(),
        &["worktree", "add", "-q", "--detach", &path, "main"],
    );
    std::fs::write(there.join("fewer.txt"), "x").unwrap();
    // It is held itself, and saved all the same.
    says(preci(&fx, &["run"]).current_dir(&there), 2);
    finds_two_lost_tests(&fx);
}

#[test]
fn a_sparse_checkout_of_the_base_that_leaves_tests_out_hides_no_lost_tests() {
    let fx = counted_with("!fs.existsSync('docs/a.md')");
    let dir = fx.dir.path();
    says(&mut preci(&fx, &["run"]), 0);
    git(
        dir,
        &["sparse-checkout", "set", "--no-cone", "/*", "!/docs/"],
    );
    says(&mut preci(&fx, &["run", "--fresh"]), 2);
    git(dir, &["sparse-checkout", "disable"]);
    let said = finds_two_lost_tests(&fx);
    assert!(said.contains("a later one fewer"), "{said}");
}

#[test]
fn a_run_of_the_base_without_its_submodule_hides_no_lost_tests() {
    let other = repo("checks: {}\n");
    let fx = counted_with("!fs.existsSync('sub/.preci.yml')");
    let dir = fx.dir.path();
    let from = other.dir.path().to_string_lossy().replace('\\', "/");
    let file = ["-c", "protocol.file.allow=always", "submodule"];
    git(dir, &[&file[..], &["add", "-q", &from, "sub"]].concat());
    commit(&fx);
    says(&mut preci(&fx, &["run"]), 0);
    git(dir, &["submodule", "deinit", "-f", "sub"]);
    says(&mut preci(&fx, &["run", "--fresh"]), 2);
    git(dir, &[&file[..], &["update", "--init"]].concat());
    finds_two_lost_tests(&fx);
}

/// The report of the failed run has three of the five tests.
#[test]
fn a_failed_run_of_the_base_hides_no_lost_tests() {
    for new_file in [false, true] {
        let fx = counted_with("false");
        if new_file {
            fx.write("notes.txt", "x");
        }
        says(&mut preci(&fx, &["run"]), 0);
        let _ = std::fs::remove_file(fx.dir.path().join("notes.txt"));
        fx.write("stop.ignored", "x");
        let failed = report(&fx, &["--fresh"]);
        assert_eq!(failed["checks"][0]["tests_run"], 3, "{failed}");
        assert_eq!(failed["checks"][0]["status"], "failed", "{failed}");
        std::fs::remove_file(fx.dir.path().join("stop.ignored")).unwrap();
        finds_two_lost_tests(&fx);
    }
}

/// All five tests ran, and one failed. The later run passed with three.
#[test]
fn a_passed_run_of_the_base_with_fewer_tests_hides_none_of_a_failed_one() {
    let fx = counted_with("fs.existsSync('fewer.ignored')");
    let script = std::fs::read_to_string(fx.dir.path().join("t.js")).unwrap();
    fx.write(
        "t.js",
        &format!("{script}\nif (fs.existsSync('red.ignored')) process.exit(1);"),
    );
    commit(&fx);
    fx.write("red.ignored", "x");
    let failed = report(&fx, &[]);
    assert_eq!(failed["checks"][0]["status"], "failed", "{failed}");
    assert_eq!(failed["checks"][0]["tests_run"], 5, "{failed}");
    std::fs::remove_file(fx.dir.path().join("red.ignored")).unwrap();
    fx.write("fewer.ignored", "x");
    let passed = report(&fx, &["--fresh"]);
    assert_eq!(passed["checks"][0]["status"], "passed", "{passed}");
    assert_eq!(passed["checks"][0]["tests_run"], 3, "{passed}");
    std::fs::remove_file(fx.dir.path().join("fewer.ignored")).unwrap();
    finds_two_lost_tests(&fx);
}

/// The base always fails, and one of its runs had a file with two more tests. Another run there without
/// it would change nothing, so the message must not name it.
#[cfg(debug_assertions)] // PRECI_TEST_APPROVE_CODE is honoured in debug builds only (R7)
#[test]
fn a_count_that_is_too_high_has_a_way_out_that_works() {
    let fx = counted();
    let dir = fx.dir.path();
    let more = COUNTED.replace(
        "* (process.env.MY_DB ? 2 : 1)",
        "+ (fs.existsSync('own.txt') ? 2 : 0)",
    );
    fx.write("t.js", &format!("{more}process.exit(1);"));
    commit(&fx);
    git(dir, &["checkout", "-qB", "main"]);
    let count = |tests: u32| {
        let run = report(&fx, &["--fresh"]);
        assert_eq!(run["checks"][0]["tests_run"], tests, "{run}");
        run["id"].as_str().unwrap().to_string()
    };
    count(5);
    fx.write("own.txt", "x");
    let high = count(7);
    std::fs::remove_file(dir.join("own.txt")).unwrap();
    count(5);
    // The branch repairs the check.
    git(dir, &["checkout", "-qb", "feature"]);
    fx.write("t.js", &more);
    git(dir, &["commit", "-qam", "repaired"]);
    let said = says(&mut preci(&fx, &["run"]), 2);
    let run = format!("run {high} of the base had 7 in `test`");
    assert!(said.contains(&run), "{said}");
    assert!(!said.contains("without them"), "{said}");
    assert!(said.contains("until the next change"), "{said}");
    assert!(said.contains("a new commit on the base branch"), "{said}");

    // An approval is for these files only.
    let held = report(&fx, &[]);
    let id = held["id"].as_str().unwrap();
    says(
        preci(&fx, &["approve", id]).env("PRECI_TEST_APPROVE_CODE", "amber-fern"),
        0,
    );
    says(&mut preci(&fx, &["run"]), 0);
    fx.write("notes.txt", "x");
    git(dir, &["add", "notes.txt"]);
    git(dir, &["commit", "-qm", "the next change"]);
    says(&mut preci(&fx, &["run"]), 2);

    // The other way is for good.
    git(dir, &["checkout", "-q", "main"]);
    one_more_commit(&fx);
    count(5);
    git(dir, &["checkout", "-q", "feature"]);
    git(dir, &["merge", "-q", "--no-edit", "main"]);
    says(&mut preci(&fx, &["run"]), 0);
    fx.write("notes.txt", "y");
    git(dir, &["commit", "-qam", "one more"]);
    says(&mut preci(&fx, &["run"]), 0);
}

/// Two tests that were never committed, in the last run on `main`.
#[test]
fn tests_in_a_new_file_do_not_count_when_there_is_a_run_without_it() {
    let fx = counted_with("!fs.existsSync('more.ignored') && !fs.existsSync('own.txt')");
    fx.write("tests.txt", "7");
    commit(&fx);
    assert_eq!(report(&fx, &[])["checks"][0]["tests_run"], 5);
    fx.write("own.txt", "x");
    assert_eq!(report(&fx, &[])["checks"][0]["tests_run"], 7);
    std::fs::remove_file(fx.dir.path().join("own.txt")).unwrap();
    on_a_branch(&fx, "7");
    says(&mut preci(&fx, &["run"]), 0);
}

/// The first run on `main` has twice as many tests, and one of its files changes meanwhile.
#[test]
fn a_run_of_the_base_whose_files_changed_meanwhile_does_not_count() {
    let fx = counted();
    let edits = "if (process.env.MY_DB) fs.writeFileSync('docs/a.md', 'b');";
    fx.write("t.js", &format!("{COUNTED}{edits}"));
    fx.write("docs/a.md", "a");
    commit(&fx);
    let dir = fx.dir.path();
    git(dir, &["checkout", "-qB", "main"]);
    let said = says(preci(&fx, &["run"]).env("MY_DB", "x"), 1);
    assert!(said.contains("docs/a.md"), "{said}");
    git(dir, &["checkout", "-q", "--", "docs/a.md"]);
    on_a_branch(&fx, "5");
    let run = report(&fx, &[]);
    assert!(!drops(&run), "{run}");
    let why = run["tests_not_compared"].as_str().unwrap();
    assert!(why.contains("has no run yet"), "{why}");
    git(dir, &["checkout", "-q", "main"]);
    says(&mut preci(&fx, &["run", "--fresh"]), 0);
    on_a_branch(&fx, "4");
    let run = report(&fx, &[]);
    assert!(
        run["guard"].to_string().contains("test count 5 → 4"),
        "{run}"
    );
}

/// As many later runs as preci keeps: of a branch, or of the base itself with fewer tests.
#[test]
fn later_runs_do_not_push_out_the_one_with_the_tests_of_the_base() {
    for of_base in [false, true] {
        let fx = counted();
        git(fx.dir.path(), &["checkout", "-q", "main"]);
        let id = report(&fx, &[])["id"].as_str().unwrap().to_string();
        let paths = preci_core::paths::PreciPaths::for_repo(&fx.repo);
        let index = preci_index::Index::open(&paths.index_db).unwrap();
        let mut later = index.report(&id).unwrap().unwrap();
        later.started_at = "2020-01-01T00:00:00Z".into();
        index.save_report(&later).unwrap();
        later.checks[0].tests_run = Some(2);
        if !of_base {
            later.commit = "1".repeat(40);
        }
        for n in 0..60 {
            later.id = preci_core::report::RunId(format!("r_{n:08x}"));
            later.started_at = format!("2021-01-01T00:00:{n:02}Z");
            index.save_report(&later).unwrap();
        }
        on_a_branch(&fx, "3");
        // This one prunes, and has no tests to compare.
        fx.write("notes.txt", "x");
        for _ in 0..2 {
            let run = report(&fx, &[]);
            assert!(
                run["guard"].to_string().contains("test count 5 → 3"),
                "{of_base}: {run}"
            );
        }
        assert!(paths.runs.join(&id).join("test.log").exists());
        assert!(index.recent_reports(1000).unwrap().len() <= 51);
    }
}

/// Nobody can commit the report away, and it adds no tests.
#[test]
fn a_report_that_nobody_ignores_is_not_called_a_new_file() {
    let fx = with_more_checks();
    fx.write(".gitignore", "");
    fx.write("second.txt", "2");
    commit(&fx);
    git(fx.dir.path(), &["checkout", "-qB", "main"]);
    for args in [&[][..], &["--only", "test"], &["--only", "second"]] {
        report(&fx, args);
        let run = report(&fx, args);
        assert_eq!(run["open_changes"]["added"], false, "{args:?}: {run}");
    }
    on_a_branch(&fx, "3");
    let said = says(&mut preci(&fx, &["run"]), 2);
    assert!(!said.contains("not committed"), "{said}");
    fx.write("notes.txt", "x");
    assert_eq!(report(&fx, &[])["open_changes"]["added"], true);
}

/// How often a run with 30 changed files asks git for the id of a file's bytes, and what it says
/// about them.
fn asked_for_ids(fx: &FixtureRepo) -> (usize, Value) {
    let to = tempfile::tempdir().unwrap();
    let trace = to.path().join("trace");
    let mut cmd = preci(fx, &["run", "--json"]);
    let out = cmd.env("GIT_TRACE", &trace).output().unwrap();
    let run: Value = preci_testkit::json_of(&out);
    let trace = std::fs::read_to_string(&trace).unwrap();
    let asks =
        |line: &&str| line.contains("built-in: git hash-object") && line.contains("--no-filters");
    let count = trace.lines().filter(asks).count();
    (count, run["open_changes"]["edited"].clone())
}

#[test]
fn many_edited_files_cost_one_question_to_git() {
    let fx = counted();
    let all = |text: &str| (0..30).for_each(|n| fx.write(&format!("many/{n}.txt"), text));
    all("a\r\n");
    commit(&fx);
    fx.write(".gitattributes", "many/* text\n");
    git(fx.dir.path(), &["add", ".gitattributes"]);
    git(fx.dir.path(), &["commit", "-qm", "attributes"]);
    all("a\r\n");
    assert!(fx.repo.changed_files("HEAD").unwrap().len() == 30);
    assert_eq!(asked_for_ids(&fx), (1, false.into()));
    fx.write("many/29.txt", "b\r\n");
    assert_eq!(asked_for_ids(&fx), (1, true.into()));
    says(&mut preci(&fx, &["remove", "guard"]), 0);
    assert_eq!(asked_for_ids(&fx), (1, true.into()));
    // Nobody needs an answer from git here.
    std::fs::remove_file(fx.dir.path().join("many/7.txt")).unwrap();
    assert_eq!(asked_for_ids(&fx), (0, true.into()));
}
