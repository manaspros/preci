//! `disabled` in every layer, and the `shared` key of `.preci.yml`.

use std::collections::BTreeMap;

use preci_core::config::{Config, parse_config};
use preci_core::hash::canonical_hash;
use preci_core::policy::{Effective, PolicySet, Stage, effective, switch_off};
use preci_core::repo_name::RepoName;

fn central(files: &[(&str, &str)]) -> PolicySet {
    let files: BTreeMap<String, String> = files
        .iter()
        .map(|(path, yaml)| {
            let head = match *path {
                "org.yml" => "name: acme\nallow: [[make], [npm]]\n",
                _ => "",
            };
            (path.to_string(), format!("{head}{yaml}"))
        })
        .collect();
    PolicySet::from_files(&files).unwrap_or_else(|e| panic!("{e}"))
}

fn yml(text: &str) -> Config {
    parse_config(text).unwrap_or_else(|e| panic!("{e}"))
}

fn app(set: &PolicySet, text: &str) -> Effective {
    let name = RepoName::parse("acme/app").unwrap();
    effective(set, &name, &yml(text)).unwrap_or_else(|e| panic!("{e}"))
}

fn running(e: &Effective) -> Vec<&str> {
    e.config.checks.keys().map(String::as_str).collect()
}

const TWO: &str = "checks: {lint: {run: [make, lint]}, e2e: {run: [make, e2e]}}\n";
const E2E_OFF: &str = "disabled: [{check: e2e, reason: the test account is locked}]\n";

#[test]
fn a_check_that_is_off_centrally_does_not_run_and_says_who_and_why() {
    let set = central(&[("org.yml", &format!("{TWO}{E2E_OFF}"))]);
    assert_eq!(set.problems(), Vec::<String>::new());
    let e = app(&set, "");
    assert_eq!(running(&e), ["lint"]);
    assert_eq!(e.off["e2e"].file, "org.yml");
    assert_eq!(e.off["e2e"].reason, "the test account is locked");
    assert!(e.off["e2e"].def.is_some());
}

#[test]
fn a_lower_layer_that_brings_the_name_does_not_turn_it_on() {
    let set = central(&[
        ("org.yml", E2E_OFF),
        (
            "teams/web.yml",
            "repos: [app]\nchecks: {e2e: {run: [make, e2e]}}",
        ),
    ]);
    assert_eq!(running(&app(&set, "")), Vec::<&str>::new());

    let only_org = central(&[("org.yml", E2E_OFF)]);
    let e = app(
        &only_org,
        "checks: {e2e: {run: [sh, anything]}, unit: {run: [make]}}",
    );
    assert_eq!(running(&e), ["unit"]);
    assert_eq!(e.off["e2e"].file, "org.yml");

    // Merging the entry away turns it on again.
    let on = central(&[("org.yml", "")]);
    assert_eq!(running(&app(&on, "checks: {e2e: {run: [sh]}}")), ["e2e"]);
}

#[test]
fn a_lower_layer_cannot_turn_off_a_check_from_above() {
    let set = central(&[("org.yml", TWO)]);
    let e = app(&set, E2E_OFF);
    assert_eq!(running(&e), ["lint", "e2e"]);
    assert!(e.off.is_empty());
    assert_eq!(e.notes.len(), 1, "{:?}", e.notes);
    assert!(e.notes[0].contains("`disabled` names the check `e2e`"));
    assert!(e.notes[0].contains("org.yml"), "{}", e.notes[0]);
    assert!(
        e.notes[0].ends_with("run `preci propose`."),
        "{}",
        e.notes[0]
    );

    // In the central files themselves it keeps the change from being merged.
    let set = central(&[
        ("org.yml", TWO),
        ("teams/web.yml", &format!("repos: [app]\n{E2E_OFF}")),
    ]);
    let problems = set.problems();
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert!(
        problems[0].starts_with("teams/web.yml: "),
        "{}",
        problems[0]
    );
    assert!(problems[0].contains("`preci policy check`"));
    assert_eq!(running(&app(&set, "")), ["lint", "e2e"]);
}

#[test]
fn a_layer_can_turn_off_what_is_at_its_own_height() {
    let set = central(&[
        ("org.yml", ""),
        (
            "teams/a.yml",
            "repos: [app]\nchecks: {e2e: {run: [make, e2e]}}",
        ),
        ("teams/b.yml", &format!("repos: [app]\n{E2E_OFF}")),
    ]);
    assert_eq!(set.problems(), Vec::<String>::new());
    let e = app(&set, "");
    assert_eq!(running(&e), Vec::<&str>::new());
    assert_eq!(e.off["e2e"].file, "teams/b.yml");

    let e = app(&central(&[("org.yml", "")]), &format!("{TWO}{E2E_OFF}"));
    assert_eq!(running(&e), ["lint"]);
    assert_eq!(e.off["e2e"].file, ".preci.yml");
}

#[test]
fn an_off_check_never_covers_a_hosted_job() {
    let jobs = "hosted: [{id: ci.yml/test, name: test, os: linux}]\n";
    let checks = "checks: {unit: {run: [make], replaces: [ci.yml/test]}, e2e: {run: [make, e2e], replaces: [ci.yml/test]}}\n";
    let on = app(&central(&[("org.yml", &format!("{jobs}{checks}"))]), "");
    assert!(on.covers("ci.yml/test", |_| true));
    let off = app(
        &central(&[("org.yml", &format!("{jobs}{checks}{E2E_OFF}"))]),
        "",
    );
    assert!(!off.covers("ci.yml/test", |_| true));
}

#[test]
fn a_check_that_waited_for_an_off_one_still_runs() {
    let checks = "checks: {e2e: {run: [make]}, after: {run: [make, x], depends_on: [e2e]}}\n";
    let e = app(&central(&[("org.yml", &format!("{checks}{E2E_OFF}"))]), "");
    assert_eq!(running(&e), ["after"]);
    assert!(e.config.checks["after"].depends_on.is_empty());
    // The repo may still name a check that only the central list knows.
    let set = central(&[("org.yml", E2E_OFF)]);
    let e = app(
        &set,
        "shared: acme/ci\nchecks: {after: {run: [x], depends_on: [e2e]}}",
    );
    assert_eq!(running(&e), ["after"]);
}

#[test]
fn the_same_command_under_another_name_is_warned_about() {
    let set = central(&[("org.yml", &format!("{TWO}{E2E_OFF}"))]);
    let e = app(
        &set,
        "checks: {browser: {run: [make, e2e]}, sh: {run: [make e2e], shell: true}, other: {run: [make, e2e], cwd: web}}",
    );
    assert_eq!(running(&e), ["lint", "browser", "sh", "other"]);
    assert_eq!(e.off["e2e"].again, ["browser", "sh"]);
    let warned: Vec<_> = e
        .notes
        .iter()
        .filter(|n| n.contains("the same command as `e2e`"))
        .collect();
    assert_eq!(warned.len(), 2, "{:?}", e.notes);
    assert!(warned[0].contains("the test account is locked"));
    assert!(warned[0].ends_with("run `preci propose`."), "{}", warned[0]);
}

#[test]
fn turning_a_check_off_changes_the_hash_and_nothing_else_does() {
    let hash = |files: &str, text: &str| app(&central(&[("org.yml", files)]), text).hash();
    assert_ne!(hash(TWO, ""), hash(&format!("{TWO}{E2E_OFF}"), ""));
    // Where the shared checks come from is not part of what runs.
    assert_eq!(hash(TWO, ""), hash(TWO, "shared: acme/ci"));
    // Configs without the new keys hash as they did before those existed.
    let json = serde_json::to_string(&yml(TWO)).unwrap();
    assert!(
        !json.contains("disabled") && !json.contains("shared"),
        "{json}"
    );
}

#[test]
fn a_repo_on_its_own_can_turn_off_its_checks() {
    let config = yml(&format!(
        "checks: {{e2e: {{run: [make, e2e]}}, last: {{run: [x], depends_on: [e2e]}}, again: {{run: [make, e2e]}}}}\n{E2E_OFF}"
    ));
    let (on, off) = switch_off(&config);
    assert_eq!(on.checks.keys().collect::<Vec<_>>(), ["last", "again"]);
    assert!(on.checks["last"].depends_on.is_empty());
    assert_eq!(off["e2e"].file, ".preci.yml");
    assert_eq!(off["e2e"].again, ["again"]);
    // Nothing off, nothing changed.
    let plain = yml(TWO);
    assert_eq!(
        canonical_hash(&switch_off(&plain).0),
        canonical_hash(&plain)
    );
}

#[test]
fn each_entry_needs_a_name_and_a_reason_and_is_there_once() {
    for (text, says) in [
        ("disabled: [{check: e2e}]", "reason"),
        ("disabled: [{check: e2e, reason: ' '}]", "reason"),
        ("disabled: [{check: '', reason: x}]", "check"),
        ("disabled: [{check: 'e*', reason: x}]", "`*`"),
        (
            "disabled: [{check: e2e, reason: x}, {check: e2e, reason: y}]",
            "twice",
        ),
        ("disabled: [e2e]", "reason"),
    ] {
        let e = parse_config(text).unwrap_err().to_string();
        assert!(e.contains(says), "{text}: {e}");
        assert!(e.contains("`preci doctor`"), "{e}");
    }
}

#[test]
fn shared_names_one_hosted_repo_and_nothing_else() {
    let shared = |text: &str| parse_config(&format!("shared: {text:?}")).map(|c| c.shared);
    for (text, name) in [
        ("acme/ci-checks", "github.com/acme/ci-checks"),
        ("gitlab.com/acme/tools/ci", "gitlab.com/acme/tools/ci"),
        ("Git.Acme.Test/Acme/CI", "git.acme.test/acme/ci"),
    ] {
        assert_eq!(shared(text).unwrap().unwrap().to_string(), name);
    }
    for bad in [
        "",
        "ci-checks",
        "https://github.com/acme/ci",
        "https://me:hunter2@github.com/acme/ci",
        "git@github.com:acme/ci",
        "file:///srv/ci.git",
        "ext::sh -c x",
        "--upload-pack=x/y",
        "-x/ci",
        "acme/-ci",
        "acme/.git",
        "acme/..",
        "../ci",
        "/srv/ci",
        "C:/src/ci",
        "acme/ci checks",
        "acme/ci\n",
    ] {
        let e = shared(bad).expect_err(bad).to_string();
        assert!(e.contains("`shared`"), "{bad}: {e}");
        assert!(!e.contains("hunter2"), "{e}");
    }
}

#[test]
fn with_shared_checks_a_name_may_come_from_them() {
    let e = parse_config("shared: acme/ci\nchecks: {a: {run: [x], depends_on: [lint]}}");
    assert!(e.is_ok(), "{e:?}");
    // Build hosts need a server.
    let e = parse_config("shared: acme/ci\nchecks: {a: {run: [x], where: host}}").unwrap_err();
    assert!(e.to_string().contains("where: host"));
}

#[test]
fn effective_says_where_each_check_comes_from_and_whether_a_stage_was_written() {
    let set = central(&[
        ("org.yml", TWO),
        ("repos/app.yml", "checks: {pci: {run: [make, pci]}}"),
    ]);
    let e = app(&set, "checks: {unit: {run: [x]}}");
    let from: Vec<_> = e
        .origins
        .iter()
        .map(|(n, f)| (n.as_str(), f.as_str()))
        .collect();
    assert_eq!(
        from,
        [
            ("e2e", "org.yml"),
            ("lint", "org.yml"),
            ("pci", "repos/app.yml"),
            ("unit", ".preci.yml")
        ]
    );
    assert_eq!((e.stage, e.stage_set), (Stage::Draft, None));
    let e = app(&central(&[("org.yml", "stage: draft")]), "");
    assert_eq!(e.stage_set, Some(Stage::Draft));
}
