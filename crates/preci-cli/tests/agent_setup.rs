//! The setup for an agent without a terminal: JSON with stable keys, no question, no colour.

use std::path::Path;
use std::process::Stdio;

use preci_testkit::fixture;
use serde_json::Value;

/// Run preci with nothing to read from, and parse all of stdout.
fn preci(dir: &Path, args: &[&str]) -> (i32, Value) {
    let mut cmd = preci_testkit::preci_command();
    // No agent of this computer is found: PATH has git and nothing else of interest.
    let out = cmd
        .args(args)
        .current_dir(dir)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(!text.contains('\u{1b}'), "colours: {text}");
    let value = serde_json::from_str(&text).unwrap_or_else(|e| {
        panic!("{e}: {text}\n{}", String::from_utf8_lossy(&out.stderr));
    });
    (out.status.code().unwrap(), value)
}

fn part<'a>(v: &'a Value, name: &str) -> &'a Value {
    v["parts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["part"] == name)
        .unwrap_or_else(|| panic!("no {name}: {v}"))
}

#[test]
fn it_lists_what_was_found_every_part_and_one_next_command() {
    let fx = fixture("empty");
    let (code, v) = preci(fx.dir.path(), &["setup", "--agent"]);
    assert_eq!(code, 0);
    assert_eq!(v["ok"], true);
    assert_eq!(v["found"]["in_repo"], true);
    for p in &preci_cli::parts::ALL {
        let shown = part(&v, p.name);
        for key in ["title", "does", "changes", "why"] {
            let text = shown[key].as_str().unwrap();
            assert!(!text.is_empty() && !text.contains('\n'), "{key}: {shown}");
        }
        for key in ["installed", "works", "recommended"] {
            assert!(shown[key].is_boolean(), "{key}: {shown}");
        }
    }
    assert!(v["person_must"].is_array());
    assert!(v["next"].as_str().unwrap().starts_with("preci "));
}

#[test]
fn an_agent_learns_what_was_not_taken_and_why() {
    let fx = fixture("empty");
    fx.write(
        ".github/workflows/ci.yml",
        "on: push\njobs:\n  j:\n    services: { db: { image: 'postgres:16' } }\n    steps:\n      - run: npm publish\n      - run: npm test\n",
    );
    let (_, v) = preci(fx.dir.path(), &["setup", "--agent"]);
    let found = &v["found"];
    assert_eq!(found["checks"], serde_json::json!([]));
    assert_eq!(found["can_pick"][0]["command"], "npm test", "{found}");
    assert_eq!(found["not_taken"][0]["name"], "j/npm-publish", "{found}");
    for step in [&found["can_pick"][0], &found["not_taken"][0]] {
        assert!(!step["reason"].as_str().unwrap().is_empty(), "{step}");
    }
    let person = v["person_must"].to_string();
    assert!(person.contains("Only when they agree"), "{person}");
}

/// An agent reads the scripts before it proposes a check, and learns which ones nobody may pick.
#[test]
fn an_agent_sees_the_scripts_and_cannot_pick_a_harmful_one() {
    let fx = fixture("empty");
    fx.write(
        ".github/workflows/ci.yml",
        "on: push\njobs:\n  j:\n    steps:\n      - uses: acme/test-everything@v1\n",
    );
    fx.write(
        "package.json",
        r#"{"scripts":{"lint":"acme-prepare && eslint .","test":"docker compose up -d && jest && vercel deploy --prod"}}"#,
    );
    let (_, v) = preci(fx.dir.path(), &["setup", "--agent"]);
    let found = &v["found"];
    let picks = found["can_pick"].as_array().unwrap();
    assert_eq!(picks.len(), 1, "{found}");
    assert_eq!(picks[0]["command"], "npm run lint", "{found}");
    assert_eq!(
        picks[0]["runs"],
        serde_json::json!(["lint: acme-prepare && eslint ."]),
        "{found}"
    );
    let not_taken = found["not_taken"].to_string();
    assert!(not_taken.contains("vercel deploy --prod"), "{found}");
    assert!(not_taken.contains("publishes"), "{found}");
}

/// A person says yes to the text that they read. Another text at that moment is shown again.
#[test]
fn a_pick_is_for_the_text_that_was_shown() {
    let fx = fixture("empty");
    let dir = fx.dir.path();
    let script = |text: &str| {
        let package = serde_json::json!({"scripts": {"test": text}});
        fx.write("package.json", &package.to_string());
    };
    let offer = || {
        let (_, v) = preci(dir, &["setup", "--agent"]);
        v["found"]["can_pick"][0].clone()
    };
    let pick = |command: &str| {
        let words = command.split(' ').skip(1);
        let mut cmd = preci_testkit::preci_command();
        cmd.args(words).current_dir(dir).stdin(Stdio::null());
        let out = cmd.output().unwrap();
        let said = [out.stdout, out.stderr].concat();
        (
            out.status.success(),
            String::from_utf8_lossy(&said).into_owned(),
        )
    };
    script("cross-env CI=1 jest");
    let shown = offer();
    assert_eq!(shown["shown_whole"], true, "{shown}");
    assert_eq!(shown["note"], serde_json::Value::Null, "{shown}");
    let command = shown["pick"].as_str().unwrap();

    // Nobody knows what that one starts.
    script("other-tool --all && jest");
    let other = offer();
    assert_eq!(other["shown_whole"], false, "{other}");
    assert_eq!(other["note"], "preci can't see what this starts", "{other}");
    let (good, said) = pick(command);
    assert!(!good, "{said}");
    assert!(said.contains("other-tool --all"), "{said}");
    assert!(!dir.join(".preci.yml").exists());

    script("cross-env CI=1 jest");
    let (good, said) = pick(command);
    assert!(good, "{said}");
    let saved = std::fs::read_to_string(dir.join(".preci.yml")).unwrap();
    assert!(saved.contains("npm"), "{saved}");
}

/// The end of a long script may be the part that matters.
#[test]
fn a_text_that_is_cut_says_so() {
    let fx = fixture("empty");
    let long: String = (0..400).map(|i| format!("acme-{i}\n")).collect();
    fx.write("scripts/test.sh", &long);
    fx.write(
        "package.json",
        r#"{"scripts":{"test":"bash scripts/test.sh && jest"}}"#,
    );
    let (_, v) = preci(fx.dir.path(), &["setup", "--agent"]);
    let offer = &v["found"]["can_pick"][0];
    assert_eq!(offer["shown_whole"], false, "{offer}");
    assert_eq!(offer["sensible"], false, "{offer}");
    assert!(offer["runs"].to_string().contains("too long"), "{offer}");
}

#[test]
fn it_installs_exactly_the_parts_named_and_removes_them_without_leftovers() {
    let fx = fixture("empty");
    let dir = fx.dir.path();
    let hook = fx.repo.common_dir.join("hooks").join("pre-push");

    // Without --yes it only shows.
    let args = ["setup", "--agent", "--parts", "git-hook,signoff"];
    let (code, v) = preci(dir, &args);
    assert_eq!((code, &v["dry_run"]), (0, &Value::Bool(true)));
    assert_eq!(part(&v, "git-hook")["result"], "would_install");
    assert!(!hook.exists());
    let next = "preci setup --agent --parts git-hook,signoff --yes";
    assert_eq!(v["next"], next);

    let words: Vec<&str> = next.split(' ').skip(1).collect();
    let (code, v) = preci(dir, &words);
    assert_eq!(code, 0, "{v}");
    assert_eq!(part(&v, "git-hook")["result"], "installed");
    assert_eq!(v["parts"].as_array().unwrap().len(), 2);
    assert!(hook.exists());
    assert_eq!(part(&v, "signoff")["result"], "installed");

    // Once more changes nothing.
    let (code, v) = preci(dir, &words);
    assert_eq!(code, 0, "{v}");
    assert_eq!(part(&v, "git-hook")["result"], "already_installed");

    let (_, v) = preci(dir, &["remove", "--agent"]);
    assert!(part(&v, "git-hook")["changes"].is_string());
    let (code, v) = preci(
        dir,
        &["remove", "--agent", "--parts", "git-hook,signoff", "--yes"],
    );
    assert_eq!(code, 0, "{v}");
    assert_eq!(part(&v, "git-hook")["result"], "removed");
    assert!(!hook.exists());
    let (_, v) = preci(dir, &["setup", "--agent"]);
    assert_eq!(part(&v, "git-hook")["installed"], false);
    assert_eq!(part(&v, "signoff")["installed"], false);
}

#[test]
fn the_git_hook_is_recommended_in_a_repo_with_the_reason() {
    let fx = fixture("empty");
    let (_, v) = preci(fx.dir.path(), &["setup", "--agent"]);
    let hook = part(&v, "git-hook");
    assert_eq!(hook["recommended"], true, "{hook}");
    assert!(hook["why"].as_str().unwrap().contains("git push"), "{hook}");
    assert!(v["next"].as_str().unwrap().contains("git-hook"), "{v}");

    let outside = tempfile::tempdir().unwrap();
    let (_, v) = preci(outside.path(), &["setup", "--agent"]);
    assert_eq!(part(&v, "git-hook")["recommended"], false, "{v}");
}

#[test]
fn a_repo_with_its_own_hooks_gets_the_line_to_add_and_no_command_that_fails() {
    let fx = fixture("empty");
    fx.write(".husky/pre-push", "npm test\n");
    let (_, v) = preci(fx.dir.path(), &["setup", "--agent"]);
    assert_eq!(part(&v, "git-hook")["recommended"], false, "{v}");
    assert!(!v["next"].as_str().unwrap().contains("git-hook"), "{v}");
    let steps = v["person_must"].to_string();
    assert!(
        steps.contains("husky") && steps.contains("hook git pre-push"),
        "{steps}"
    );
    let kept = std::fs::read_to_string(fx.dir.path().join(".husky/pre-push")).unwrap();
    assert_eq!(kept, "npm test\n");
}

/// These need a name or a decision that only the person has.
#[test]
fn the_parts_of_the_repo_say_what_they_need() {
    let fx = fixture("empty");
    let dir = fx.dir.path();
    let (_, v) = preci(dir, &["setup", "--agent"]);
    assert_eq!(v["parts"].as_array().unwrap().len(), 22);
    for name in ["shared", "evals", "hosts", "server"] {
        assert_eq!(part(&v, name)["recommended"], false);
        assert_ne!(part(&v, name)["why"], "");
        let (code, v) = preci(dir, &["setup", "--agent", "--parts", name, "--yes"]);
        assert_eq!(code, 1, "{v}");
        assert!(part(&v, name)["reason"].is_string(), "{v}");
        assert!(v["next"].as_str().unwrap().starts_with("preci "), "{v}");
        assert!(!dir.join(".preci.yml").exists(), "{name} wrote a file");
    }
    let (_, v) = preci(dir, &["setup", "--agent", "--parts", "shared", "--yes"]);
    assert_eq!(v["next"], "preci add shared owner/name");
}

#[test]
fn an_error_is_json_too_with_one_next_command() {
    let fx = fixture("empty");
    let dir = fx.dir.path();
    for args in [
        &["setup", "--agent", "--parts", "nope", "--yes"][..],
        &["setup", "--agent", "--yes"],
        &["remove", "--agent", "--parts", "nope", "--yes"],
    ] {
        let (code, v) = preci(dir, args);
        assert_eq!(code, 1, "{v}");
        assert_eq!(v["ok"], false);
        assert!(v["error"].is_string(), "{v}");
        assert!(v["next"].as_str().unwrap().starts_with("preci "), "{v}");
    }
}

#[test]
fn removing_what_was_never_there_says_so() {
    let fx = fixture("empty");
    let args = ["remove", "--agent", "--parts", "git-hook", "--yes"];
    let (code, v) = preci(fx.dir.path(), &args);
    assert_eq!(code, 1, "{v}");
    assert_eq!(part(&v, "git-hook")["result"], "failed");
    assert!(part(&v, "git-hook")["reason"].is_string());
}

#[test]
fn doctor_for_an_agent_names_the_next_command() {
    let fx = fixture("empty");
    let (code, v) = preci(fx.dir.path(), &["doctor", "--agent"]);
    assert_eq!(code == 0, v["ok"] == true, "{v}");
    assert!(v["findings"].is_array());
    assert!(v["next"].is_string() || v["ok"] == true, "{v}");
}

/// cmd starts it when a person types `preci` in the repo, and so does a `PATH` with that folder.
#[test]
fn doctor_names_a_preci_in_the_repo_folder() {
    let fx = fixture("empty");
    let dir = std::fs::canonicalize(fx.dir.path()).unwrap();
    let name = if cfg!(windows) { "preci.exe" } else { "preci" };
    let said = || {
        let path = std::env::var_os("PATH").unwrap_or_default();
        let folders = [dir.clone()]
            .into_iter()
            .chain(std::env::split_paths(&path));
        let mut doctor = preci_testkit::preci_command();
        let out = doctor
            .args(["doctor", "--agent"])
            .current_dir(&dir)
            .env("PATH", std::env::join_paths(folders).unwrap())
            .stdin(Stdio::null())
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    assert!(!said().contains("is a program in this repo"), "{}", said());
    fx.write(name, "planted");
    let said = said();
    assert!(said.contains("is a program in this repo"), "{said}");
    assert!(said.contains("find out who added it"), "{said}");
}
