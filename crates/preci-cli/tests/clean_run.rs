//! `preci run --clean`, and a push with `clean: true`: the checks run on a clean copy of `HEAD`, and
//! get a short list of variables.

use std::path::Path;
use std::process::{Command, Output};

use preci_testkit::{FixtureRepo, fake_tool_path, fixture, preci_command, sandboxed};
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
    let said = text(&out);
    assert_eq!(out.status.code(), Some(code), "{said}");
    said
}

fn report(fx: &FixtureRepo, args: &[&str]) -> Value {
    let args = [&["run", "--json"], args].concat();
    let out = preci(fx, &args).output().unwrap();
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: {}", text(&out)))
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
