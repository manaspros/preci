//! Which hosted jobs a passing local run can stand in for, and the lines that make GitHub skip them.

use std::collections::BTreeSet;
use std::path::Path;

use preci_core::config::{Config, Os, parse_config};
use preci_discover::skip::{self, Event, HostedFile, Planned};

const CI: &str = "\
name: CI # the name
on: [push, pull_request]
jobs:
  # Fast ones first.
  test:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
      - run: npm ci
      - run: npm test
  lint:
    runs-on: ubuntu-latest
    steps:
      - run: npm run lint
";

fn config(checks: &str) -> Config {
    parse_config(&format!("version: 1\nchecks:\n{checks}")).unwrap()
}

fn both() -> Config {
    config("  test:\n    run: [npm, test]\n  lint:\n    run: npm run lint\n    shell: true\n")
}

fn read(text: &str) -> HostedFile {
    skip::read(Path::new("."), "ci.yml", text).unwrap()
}

/// The jobs that get the condition, and why the others don't.
fn plan(text: &str, config: &Config, here: Os) -> (BTreeSet<String>, String) {
    let plan = read(text).plan(config, here, "main");
    let mut why = String::new();
    let mut yes = BTreeSet::new();
    for (id, planned) in plan {
        match planned {
            Planned::Skipped { .. } => {
                yes.insert(id);
            }
            other => why.push_str(&format!("{id}: {other:?}\n")),
        }
    }
    (yes, why)
}

/// What a check has to say about the step of `job` on another system.
fn claim_of(text: &str, job: &str) -> String {
    let plan = read(text).plan(&both(), Os::Windows, "main");
    match &plan.iter().find(|(id, _)| id == job).unwrap().1 {
        Planned::OtherSystem { claims, .. } => claims[0].step.clone(),
        other => panic!("{other:?}"),
    }
}

fn names(list: &[&str]) -> BTreeSet<String> {
    list.iter().map(|s| s.to_string()).collect()
}

#[test]
fn a_job_is_covered_when_each_of_its_checks_runs_here() {
    assert_eq!(plan(CI, &both(), Os::Linux).0, names(&["test", "lint"]));
    let (yes, why) = plan(CI, &config("  test:\n    run: [npm, test]\n"), Os::Linux);
    assert_eq!(yes, names(&["test"]));
    assert!(why.contains("npm run lint"), "{why}");
    // A step that is new on GitHub.
    let more = CI.replace(
        "      - run: npm test\n",
        "      - run: npm test\n      - run: npm run e2e\n",
    );
    let (yes, why) = plan(&more, &both(), Os::Linux);
    assert_eq!(yes, names(&["lint"]));
    assert!(why.contains("npm run e2e"), "{why}");
}

#[test]
fn the_same_words_in_another_folder_or_with_other_settings_are_another_check() {
    let folder = CI.replace(
        "- run: npm test",
        "- run: npm test\n        working-directory: web",
    );
    assert!(!plan(&folder, &both(), Os::Linux).0.contains("test"));
    let there = config("  test:\n    run: [npm, test]\n    cwd: web\n");
    assert!(plan(&folder, &there, Os::Linux).0.contains("test"));
    let env = CI.replace(
        "- run: npm test",
        "- run: npm test\n        env: {SUITE: all, CI: true}",
    );
    assert!(!plan(&env, &both(), Os::Linux).0.contains("test"));
    let there = config("  test:\n    run: [npm, test]\n    env: {SUITE: all}\n");
    assert!(plan(&env, &there, Os::Linux).0.contains("test"));
    // And the other way round.
    assert!(!plan(CI, &there, Os::Linux).0.contains("test"));
}

#[test]
fn each_line_of_a_step_can_have_its_own_check() {
    let text = CI.replace(
        "- run: npm test",
        "- run: |\n          npm test\n          npm run lint",
    );
    assert!(plan(&text, &both(), Os::Linux).0.contains("test"));
    let text = CI.replace(
        "- run: npm test",
        "- run: |\n          npm test\n          npm run e2e",
    );
    assert!(!plan(&text, &both(), Os::Linux).0.contains("test"));
    let text = CI.replace(
        "- run: npm test",
        "- run: |\n          if x; then\n          npm test\n          fi",
    );
    assert!(!plan(&text, &both(), Os::Linux).0.contains("test"));
}

#[test]
fn another_system_counts_only_when_the_checks_say_so() {
    let (yes, why) = plan(CI, &both(), Os::Windows);
    assert!(yes.is_empty() && why.contains("OtherSystem"), "{why}");
    let (test, lint) = (claim_of(CI, "test"), claim_of(CI, "lint"));
    assert!(test.starts_with("ci.yml/test: npm test #"), "{test}");
    let said = config(&format!(
        "  test:\n    run: [npm, test]\n    replaces: [\"{test}\"]\n  lint:\n    run: [npx, eslint, .]\n    replaces: [\"{lint}\"]\n",
    ));
    assert_eq!(plan(CI, &said, Os::Windows).0, names(&["test", "lint"]));
    // Without the number, or after any part of the step changed, it is asked about again.
    let old = config("  test:\n    run: [npm, test]\n    replaces: [\"ci.yml/test: npm test\"]\n");
    assert!(plan(CI, &old, Os::Windows).1.contains("Changed"));
    for more in ["env: {SUITE: all}", "working-directory: web", "shell: bash"] {
        let text = CI.replace(
            "- run: npm test",
            &format!("- run: npm test\n        {more}"),
        );
        let (yes, why) = plan(&text, &said, Os::Windows);
        assert!(
            !yes.contains("test") && why.contains("Changed"),
            "{more}: {why}"
        );
    }
    // The claim is about one step. A job alone, as for the savings, covers nothing.
    let job = config(
        "  lint:\n    run: [npx, eslint, .]\n    replaces: [\"ci.yml/lint: npm run other\"]\n",
    );
    assert!(plan(CI, &job, Os::Linux).0.is_empty());
}

#[test]
fn a_check_that_never_runs_here_covers_nothing() {
    let remote = config("  test:\n    run: [npm, test]\n    where: remote\n");
    assert!(plan(CI, &remote, Os::Linux).0.is_empty());
}

#[test]
fn jobs_that_nothing_here_can_stand_in_for() {
    let with = |more: &str| {
        CI.replace(
            "  test:\n    runs-on: ubuntu-latest\n",
            &format!("  test:\n    runs-on: ubuntu-latest\n{more}"),
        )
    };
    for (more, word) in [
        (
            "    strategy:\n      matrix:\n        node: [18, 20]\n",
            "matrix",
        ),
        (
            "    services:\n      db:\n        image: postgres\n",
            "services",
        ),
        ("    container: node:20\n", "container"),
        ("    environment: prod\n", "environment"),
        ("    permissions: write-all\n", "write"),
        ("    if: always()\n", "if:"),
        ("    if: github.actor != 'x'\n", ""),
        ("    outputs:\n      x: y\n", ""),
    ] {
        let (yes, why) = plan(&with(more), &both(), Os::Linux);
        if word.is_empty() {
            assert!(yes.contains("test"), "{why}");
        } else {
            assert!(!yes.contains("test") && why.contains(word), "{word}: {why}");
        }
        assert!(yes.contains("lint"), "{why}");
    }
    for (step, word) in [
        ("- run: npm publish", "npm publish"),
        ("- uses: codecov/codecov-action@v4", "codecov"),
        ("- run: echo ${{ github.token }} && npm test", "npm test"),
    ] {
        let text = CI.replace("- run: npm ci", step);
        let (yes, why) = plan(&text, &both(), Os::Linux);
        assert!(!yes.contains("test") && why.contains(word), "{step}: {why}");
    }
    let own = CI.replace("runs-on: ubuntu-latest", "runs-on: [self-hosted, big]");
    assert!(plan(&own, &both(), Os::Linux).0.is_empty());
    for on in [
        "on: [push, pull_request_target]",
        "on: [push, workflow_call]",
        "on:\n  push:\n    branches: [main]",
    ] {
        let text = CI.replace("on: [push, pull_request]", on);
        assert!(plan(&text, &both(), Os::Linux).0.is_empty(), "{on}");
    }
}

#[test]
fn a_job_that_waits_for_a_skipped_one_is_never_lost() {
    let with = |job: &str| format!("{CI}{job}");
    let test_stays = |job: &str, word: &str| {
        let (yes, why) = plan(&with(job), &both(), Os::Linux);
        assert_eq!(yes, names(&["lint"]), "{job}: {why}");
        assert!(why.contains(word), "{job}: {why}");
    };
    // It deploys, so it isn't touched, and it would be skipped, too.
    test_stays(
        "  preview:\n    needs: test\n    environment: preview\n    steps: []\n",
        "preview",
    );
    test_stays(
        "  preview:\n    needs: test\n    steps:\n      - run: npm publish\n",
        "preview",
    );
    // It looks at the result.
    test_stays(
        "  all:\n    needs: [test]\n    if: always()\n    steps:\n      - run: test ${{ needs.test.result }} = success\n",
        "all",
    );
    // Through another job.
    test_stays(
        "  mid:\n    needs: test\n    steps:\n      - run: make thing\n  out:\n    needs: mid\n    environment: x\n    steps: []\n",
        "out",
    );

    // The default branch is never marked, so there `test` runs.
    let main = "  deploy:\n    needs: test\n    if: github.ref == 'refs/heads/main' && github.event_name == 'push'\n    environment: prod\n    steps:\n      - run: ./deploy.sh\n";
    assert_eq!(
        plan(&with(main), &both(), Os::Linux).0,
        names(&["test", "lint"])
    );
    let or = main.replace("&&", "||");
    assert_eq!(plan(&with(&or), &both(), Os::Linux).0, names(&["lint"]));
    let not = main.replace(
        "github.ref == 'refs/heads/main' && github.event_name == 'push'",
        "\"!(true && github.ref == 'refs/heads/main' && true)\"",
    );
    assert_eq!(plan(&with(&not), &both(), Os::Linux).0, names(&["lint"]));

    // A job that only needs it to be over gets the condition that lets it run.
    let e2e = with("  e2e:\n    needs: test\n    steps:\n      - run: make e2e\n");
    let plan = read(&e2e).plan(&both(), Os::Linux, "main");
    let e2e_plan = &plan.iter().find(|(id, _)| id == "e2e").unwrap().1;
    assert!(matches!(e2e_plan, Planned::RunsAfter), "{e2e_plan:?}");
}

#[test]
fn an_edit_adds_one_line_per_job_and_undo_gives_the_file_back() {
    let after = format!("{CI}  e2e:\n    needs: test\n    steps:\n      - run: make e2e\n");
    for text in [CI.to_string(), after, CI.replace('\n', "\r\n")] {
        let file = read(&text);
        let plan = file.plan(&both(), Os::Linux, "main");
        let edited = file.edit(&text, &plan, "main").unwrap();
        let new: Vec<&str> = edited
            .lines()
            .filter(|l| !text.lines().any(|t| t == *l))
            .collect();
        assert!(
            new.len() >= 2 && new.iter().all(|l| l.starts_with("    if: ${{ ")),
            "{edited}"
        );
        assert_eq!(edited.contains("\r\n"), text.contains("\r\n"));
        assert_eq!(skip::take_out(&edited, "main").unwrap(), text);
        // A second time there is nothing to do, and the jobs count as prepared.
        let again = read(&edited);
        let first = plan;
        let plan = again.plan(&both(), Os::Linux, "main");
        for (was, is) in first.iter().zip(&plan) {
            assert!(
                was == is || matches!(was.1, Planned::RunsAfter),
                "{was:?} {is:?}"
            );
        }
        assert_eq!(again.edit(&edited, &plan, "main").unwrap(), edited);
        assert_eq!(again.prepared(), ["test", "lint"]);
    }
}

#[test]
fn the_condition_is_exactly_this_line() {
    let file = read(CI);
    let plan = file.plan(&both(), Os::Linux, "main");
    let edited = file.edit(CI, &plan, "main").unwrap();
    let line = "    if: ${{ github.run_attempt > 1 || (github.base_ref != '' && github.base_ref != 'main') || !contains(vars[format('PRECI_PASSED_{0}', github.event.pull_request.head.sha || github.sha)], format('{0}:{1}:ci.yml/test;', github.event_name, github.head_ref || github.ref)) }} # added by preci hosted\n";
    assert!(edited.contains(&format!("  test:\n{line}")), "{edited}");
    assert_eq!(
        skip::entry(Event::Push, "feat/x", "ci.yml", "test"),
        "push:refs/heads/feat/x:ci.yml/test;"
    );
    assert_eq!(
        skip::entry(Event::PullRequest, "feat/x", "ci.yml", "test"),
        "pull_request:feat/x:ci.yml/test;"
    );
    // A run that a person starts by hand looks for `workflow_dispatch:`, which is never there.
    let hand = CI.replace(
        "[push, pull_request]",
        "[push, pull_request, workflow_dispatch]",
    );
    let file = read(&hand);
    let plan = file.plan(&both(), Os::Linux, "main");
    let edited = file.edit(&hand, &plan, "main").unwrap();
    assert!(edited.contains(line), "{edited}");
}

#[test]
fn a_condition_of_its_own_is_joined() {
    for (own, inner) in [
        (
            "github.event_name == 'push' || github.actor == 'x'",
            "github.event_name == 'push' || github.actor == 'x'",
        ),
        ("${{ github.actor != 'x' }} # why", "github.actor != 'x'"),
        ("\"github.actor != 'x'\"", "github.actor != 'x'"),
    ] {
        let text = CI.replace("  test:\n", &format!("  test:\n    if: {own}\n"));
        let file = read(&text);
        let edited = file
            .edit(&text, &file.plan(&both(), Os::Linux, "main"), "main")
            .unwrap();
        assert!(
            edited.contains(&format!(
                "    if: ${{{{ ({inner}) && (github.run_attempt > 1 || "
            )),
            "{edited}"
        );
        assert_eq!(skip::take_out(&edited, "main").unwrap(), text);
        assert_eq!(read(&edited).prepared(), ["test", "lint"]);
    }
    // More than one line isn't replaced.
    let text = CI.replace(
        "  test:\n",
        "  test:\n    if: >-\n      github.actor != 'x' &&\n      github.actor != 'y'\n",
    );
    let file = read(&text);
    let plan = file.plan(&both(), Os::Linux, "main");
    assert!(
        file.edit(&text, &plan, "main")
            .unwrap_err()
            .contains("by hand")
    );
}

#[test]
fn one_leg_of_a_matrix_becomes_a_job_with_the_same_check_name() {
    let text = CI.replace(
        "  test:\n    runs-on: ubuntu-latest\n",
        "  test:\n    runs-on: ${{ matrix.os }}\n    strategy:\n      fail-fast: false\n      matrix:\n        os: [ubuntu-latest, windows-latest]\n",
    );
    let split = read(&text).split(&text, Os::Linux);
    assert!(
        split.contains(
            "  test-ubuntu-latest:\n    name: test (ubuntu-latest)\n    runs-on: ubuntu-latest\n"
        ),
        "{split}"
    );
    assert!(split.contains("        os: [windows-latest] #"), "{split}");
    assert_eq!(skip::take_out(&split, "main").unwrap(), text);
    let (yes, why) = plan(&split, &both(), Os::Linux);
    assert_eq!(yes, names(&["test-ubuntu-latest", "lint"]), "{why}");
    let named = text.replace("  test:\n", "  test:\n    name: all on ${{ matrix.os }}\n");
    assert!(
        read(&named)
            .split(&named, Os::Linux)
            .contains("    name: all on ubuntu-latest\n")
    );
    // Not certain: no leg for this system, a second dimension, more use of the matrix, or a job
    // that waits for it.
    for (text, here) in [
        (text.clone(), Os::Macos),
        (
            text.replace("        os: [", "        node: [18, 20]\n        os: ["),
            Os::Linux,
        ),
        (
            text.replace(
                "- run: npm test",
                "- run: npm test\n        if: matrix.os != 'x'",
            ),
            Os::Linux,
        ),
        (
            format!("{text}  after:\n    needs: test\n    steps: []\n"),
            Os::Linux,
        ),
    ] {
        assert_eq!(read(&text).split(&text, here), text);
    }
}

#[test]
fn a_file_that_cannot_be_edited_line_by_line_is_refused() {
    let flow = "on: push\njobs: {test: {runs-on: ubuntu-latest, steps: [{run: npm test}]}}\n";
    let file = read(flow);
    let plan = file.plan(&both(), Os::Linux, "main");
    assert!(file.edit(flow, &plan, "main").is_err());
}

#[test]
fn the_checks_file_gets_the_claim_under_its_check() {
    let text = "version: 1\nchecks:\n  # mine\n  test:\n    run: [npm, test] # all\n  lint:\n    run: [npx, eslint, .]\n";
    let one = "ci.yml/test: npm test #0123abcd".to_string();
    let said = skip::claim(text, "test", std::slice::from_ref(&one)).unwrap();
    assert!(
        said.contains("    run: [npm, test] # all\n")
            && said.contains("    replaces: [\"ci.yml/test: npm test #0123abcd\"] #"),
        "{said}"
    );
    let config = parse_config(&said).unwrap();
    assert_eq!(config.checks["test"].replaces, [one.as_str()]);
    assert_eq!(skip::take_out(&said, "main").unwrap(), text);
    // A second one joins it, and a newer one about the same step takes its place.
    let two = "ci.yml/x: npm test #0123abcd".to_string();
    let new = "ci.yml/test: npm test #ffffffff".to_string();
    let more = skip::claim(&said, "test", std::slice::from_ref(&two)).unwrap();
    let more = skip::claim(&more, "test", std::slice::from_ref(&new)).unwrap();
    let config = parse_config(&more).unwrap();
    assert_eq!(config.checks["test"].replaces, [two, new]);
    assert_eq!(skip::take_out(&more, "main").unwrap(), text);
}

#[test]
fn runs_that_were_replaced_are_cancelled_and_nothing_runs_twice() {
    let tidied = |text: &str, checks: &Config| {
        let file = read(text);
        file.tidy(text, "main", checks, &file.plan(checks, Os::Linux, "main"))
    };
    // The run for a push is the only one that GitHub can skip when it runs pull requests in full.
    assert!(!tidied(CI, &both()).contains("branches:"));
    let skips = Config {
        hosted_pull_requests: preci_core::config::PullRequests::Skip,
        ..both()
    };
    let tidy = tidied(CI, &skips);
    assert_eq!(skip::take_out(&tidy, "main").unwrap(), CI);
    assert!(
        tidy.contains("${{ github.ref == 'refs/heads/main' && github.run_id || ")
            && tidy.contains("  cancel-in-progress: true"),
        "{tidy}"
    );
    assert!(
        tidy.contains("  push: # added by preci hosted\n    branches: [main]"),
        "{tidy}"
    );
    // It releases, or it decides itself.
    for text in [
        CI.replace("- run: npm ci", "- run: npm publish"),
        CI.replace("jobs:\n", "concurrency: x\njobs:\n")
            .replace("[push, pull_request]", "push"),
        CI.replace(
            "on: [push, pull_request]",
            "on:\n  push:\n    paths: [a]\n  pull_request:\nconcurrency: x",
        ),
    ] {
        assert_eq!(tidied(&text, &skips), text);
    }
}

/// The line has to be valid whatever the condition of the job says.
#[test]
fn the_new_line_is_valid_yaml_or_the_job_is_left_alone() {
    for (own, word) in [
        ("\"github.actor != 'a: b'\"", Some("a: b")),
        ("\"github.actor != 'a #b'\"", Some("a #b")),
        // GitHub puts the parts together, so nothing can be added around it.
        ("${{ github.actor }} != ${{ 'x' }}", None),
        ("a ${{ github.actor }}", None),
    ] {
        let text = CI.replace("  test:\n", &format!("  test:\n    if: {own}\n"));
        let file = read(&text);
        let plan = file.plan(&both(), Os::Linux, "main");
        let edited = file.edit(&text, &plan, "main");
        let edited = edited.unwrap_or_else(|why| panic!("{own}: {why}"));
        let again = read(&edited);
        match word {
            Some(word) => {
                assert!(again.prepared().contains(&"test"), "{edited}");
                assert!(edited.contains(word), "{edited}");
            }
            None => {
                assert_eq!(again.prepared(), ["lint"], "{edited}");
                assert!(edited.contains(&format!("    if: {own}\n")), "{edited}");
            }
        }
    }
}

/// `CI` with more in it: at the top, for the job `test`, for its first step and for `npm test`.
fn ci(top: &str, job: &str, first: &str, step: &str) -> String {
    CI.replace("jobs:\n", &format!("{top}jobs:\n"))
        .replace("  test:\n", &format!("  test:\n{job}"))
        .replace(
            "      - uses: actions/checkout@v4\n",
            &format!("      - uses: actions/checkout@v4\n{first}"),
        )
        .replace(
            "      - run: npm test\n",
            &format!("      - run: npm test\n{step}"),
        )
}

/// GitHub gets new keys, and one that preci doesn't know can change what a job checks.
#[test]
fn a_key_that_preci_does_not_know_keeps_the_job_running() {
    let on = |events: &str| CI.replace("on: [push, pull_request]\n", events);
    let setup = |with: &str| {
        CI.replace(
            "      - run: npm ci\n",
            &format!(
                "      - uses: actions/setup-node@v4\n        with: {with}\n      - run: npm ci\n"
            ),
        )
    };
    for (level, text) in [
        ("workflow", ci("invented: 1\n", "", "", "")),
        ("event", on("on: [push, pull_request, invented]\n")),
        (
            "filter",
            on("on:\n  push:\n    invented: [x]\n  pull_request:\n"),
        ),
        (
            "permissions",
            ci("permissions: {invented: read}\n", "", "", ""),
        ),
        ("defaults", ci("defaults: {invented: {}}\n", "", "", "")),
        (
            "defaults.run",
            ci("defaults: {run: {invented: x}}\n", "", "", ""),
        ),
        (
            "concurrency",
            ci("concurrency: {group: a, invented: x}\n", "", "", ""),
        ),
        ("job", ci("", "    invented: 1\n", "", "")),
        (
            "job defaults",
            ci("", "    defaults: {run: {invented: x}}\n", "", ""),
        ),
        (
            "job permissions",
            ci("", "    permissions: {invented: read}\n", "", ""),
        ),
        ("setup step", ci("", "", "        invented: 1\n", "")),
        ("step", ci("", "", "", "        invented: 1\n")),
        // A real one: the next step doesn't wait for it.
        ("step", ci("", "", "", "        background: true\n")),
        ("checkout", ci("", "", "        with: {invented: 1}\n", "")),
        ("setup action", setup("{node-version: 20, invented: 1}")),
        (
            "action",
            CI.replace("- run: npm ci", "- uses: actions/setup-invented@v1"),
        ),
        (
            "action of another job",
            CI.replace("- run: npm ci", "- uses: actions/download-artifact@v4"),
        ),
    ] {
        let (yes, why) = plan(&text, &both(), Os::Linux);
        assert!(!yes.contains("test"), "{level}: {text}");
        let named = ["invented", "background", "download-artifact"];
        assert!(named.iter().any(|n| why.contains(n)), "{level}: {why}");
    }
}

/// Nobody here knows the value, so nobody can say that the check here has the same one.
#[test]
fn a_value_that_only_github_can_work_out_keeps_the_job_running() {
    let flags = "env: {RUSTFLAGS: \"${{ runner.os == 'Linux' && '-D warnings' || '' }}\"}\n";
    let mode = "env: {MODE: \"${{ vars['MODE'] }}\"}\n";
    for text in [
        ci(flags, "", "", ""),
        ci("", &format!("    {flags}"), "", ""),
        ci("", "", "", &format!("        {flags}")),
        ci(mode, "", "", ""),
        ci("", "", "", &format!("        {mode}")),
        ci("", "", &format!("        {mode}"), ""),
        CI.replace("run: npm ci", "run: npm ci --registry ${{ vars.R }}"),
        CI.replace(
            "- run: npm ci",
            "- uses: actions/setup-node@v4\n        with: {node-version: \"${{ vars.NODE }}\"}",
        ),
    ] {
        let (yes, why) = plan(&text, &both(), Os::Linux);
        assert!(!yes.contains("test"), "{text}");
        assert!(why.contains("GitHub"), "{why}");
    }
}

#[test]
fn a_checkout_of_anything_else_keeps_the_job_running() {
    for with in [
        "ref: develop",
        "repository: acme/other",
        "path: sub",
        "submodules: true",
        "lfs: true",
        "sparse-checkout: src",
        "ref: \"${{ github.event.pull_request.head.sha }}\"",
    ] {
        let text = ci("", "", &format!("        with: {{{with}}}\n"), "");
        let (yes, why) = plan(&text, &both(), Os::Linux);
        let key = with.split(':').next().unwrap();
        assert!(!yes.contains("test") && why.contains(key), "{with}: {why}");
    }
}

/// What is common and changes nothing doesn't stop the skipping.
#[test]
fn harmless_keys_are_known() {
    let top = "run-name: by ${{ github.actor }}\npermissions: {contents: read}\ncache-mode: read\nenv: {NODE: 20, CI: true}\nconcurrency:\n  group: ${{ github.ref }}\n  cancel-in-progress: true\n";
    let job = "    name: The tests\n    timeout-minutes: 10\n    continue-on-error: false\n    permissions: read-all\n";
    let first = "        id: code\n        name: Get ${{ github.sha }}\n        with: {fetch-depth: 0, persist-credentials: false}\n      - uses: actions/setup-node@v4\n        with: {node-version: \"${{ env.NODE }}\", cache: npm}\n      - uses: actions/cache@v4\n        with:\n          path: ~/.npm\n          key: npm-${{ hashFiles('package-lock.json') }}\n";
    let step = "        name: Test\n        timeout-minutes: 5\n";
    let text = ci(top, job, first, step);
    let checks = config("  test:\n    run: [npm, test]\n    env: {NODE: '20'}\n");
    let (yes, why) = plan(&text, &checks, Os::Linux);
    assert!(yes.contains("test"), "{why}");
}

/// A yes is about the step on that computer, with those tools.
#[test]
fn a_claim_is_about_the_computer_and_its_tools_too() {
    let node = |version: &str| {
        CI.replace(
            "      - run: npm ci\n",
            &format!("      - uses: actions/setup-node@v4\n        with: {{node-version: {version}, cache: npm}}\n      - run: npm ci\n"),
        )
    };
    let text = node("20");
    let said = config(&format!(
        "  test:\n    run: [npm, test]\n    replaces: [\"{}\"]\n",
        claim_of(&text, "test")
    ));
    assert!(plan(&text, &said, Os::Windows).0.contains("test"));
    for (what, other) in [
        ("another version", node("12")),
        (
            "another system",
            text.replacen("ubuntu-latest", "macos-latest", 1),
        ),
        (
            "another processor",
            text.replacen("ubuntu-latest", "ubuntu-24.04-arm", 1),
        ),
        (
            "one more tool",
            text.replace(
                "      - run: npm ci\n",
                "      - uses: actions/setup-go@v5\n        with: {go-version: 1.22}\n      - run: npm ci\n",
            ),
        ),
    ] {
        let (yes, why) = plan(&other, &said, Os::Windows);
        assert!(
            !yes.contains("test") && why.contains("Changed"),
            "{what}: {why}"
        );
    }
    // What changes nothing doesn't ask again.
    let more = text.replacen("    runs-on:", "    timeout-minutes: 9\n    runs-on:", 1);
    assert!(plan(&more, &said, Os::Windows).0.contains("test"));
}

/// The same system on another processor is another computer.
#[test]
fn another_processor_needs_a_yes_too() {
    let text = CI.replace("ubuntu-latest", "windows-11-arm");
    let (yes, why) = plan(&text, &both(), Os::Windows);
    assert!(yes.is_empty() && why.contains("OtherSystem"), "{why}");
}

/// `toJSON(needs)` has no dot, and a gate job reads "skipped" there.
#[test]
fn a_job_that_reads_all_results_keeps_the_ones_before_it() {
    for all in ["toJSON(needs)", "needs['test'].result", "toJson( needs )"] {
        let gate = format!(
            "{CI}  gate:\n    needs: test\n    runs-on: ubuntu-latest\n    steps:\n      - run: ./gate.sh\n        env: {{N: \"${{{{ {all} }}}}\"}}\n"
        );
        let (yes, why) = plan(&gate, &both(), Os::Linux);
        assert_eq!(yes, names(&["lint"]), "{all}: {why}");
        assert!(why.contains("gate"), "{why}");
    }
}

/// With the name of the workflow in it, two files called `CI` would cancel each other.
#[test]
fn the_group_of_runs_is_the_one_of_the_file() {
    let group = |name: &str| {
        let file = skip::read(Path::new("."), name, CI).unwrap();
        let plan = file.plan(&both(), Os::Linux, "main");
        let text = file.tidy(CI, "main", &both(), &plan);
        assert_eq!(skip::take_out(&text, "main").unwrap(), CI);
        let line = text.lines().find(|l| l.starts_with("  group:"));
        line.unwrap().to_string()
    };
    assert!(group("ci.yml").contains("ci.yml"), "{}", group("ci.yml"));
    assert_ne!(group("ci.yml"), group("b.yml"));
}

/// Undo keeps every word that a person wrote, or changes nothing.
#[test]
fn undo_keeps_what_a_person_wrote_beside_it() {
    let skips = Config {
        hosted_pull_requests: preci_core::config::PullRequests::Skip,
        ..both()
    };
    let maps = CI.replace("on: [push, pull_request]", "on:\n  push:\n  pull_request:");
    for start in [CI, &maps] {
        let file = read(start);
        let plan = file.plan(&skips, Os::Linux, "main");
        let text = file.edit(start, &plan, "main").unwrap();
        let text = file.tidy(&text, "main", &skips, &plan);
        assert_eq!(skip::take_out(&text, "main").unwrap(), start);
        let branches = "    branches: [main] # added by preci hosted\n";
        assert!(text.contains(branches), "{text}");
        for (what, edited) in [
            (
                "tags",
                text.replace(branches, &format!("{branches}    tags: ['v*']\n")),
            ),
            (
                "tags after a comment",
                text.replace(
                    branches,
                    &format!("{branches}    # ours\n    tags: ['v*']\n"),
                ),
            ),
            (
                "a key of the group",
                text.replace(
                    "  cancel-in-progress: true # added by preci hosted\n",
                    "  cancel-in-progress: true # added by preci hosted\n  queue: single\n",
                ),
            ),
            (
                "a comment behind a condition",
                text.replacen(
                    "}} # added by preci hosted",
                    "}} # added by preci hosted. MINE: see issue 12",
                    1,
                ),
            ),
            (
                "a comment in place of the mark",
                text.replacen("}} # added by preci hosted", "}} # MINE", 1),
            ),
            (
                "a comment behind the filter",
                text.replace(
                    branches,
                    "    branches: [main] # added by preci hosted, MINE\n",
                ),
            ),
        ] {
            assert_ne!(edited, text, "{what}");
            let undone = skip::take_out(&edited, "main");
            let why = undone.expect_err(what);
            assert!(why.contains("line "), "{what}: {why}");
        }
        // A comment in a line of its own stays where it is.
        let own = text.replace("  lint:\n", "  # MINE\n  lint:\n");
        assert_eq!(
            skip::take_out(&own, "main").unwrap(),
            start.replace("  lint:\n", "  # MINE\n  lint:\n")
        );
    }
}

/// GitHub compares an entry without regard to case, so these two share one.
#[test]
fn files_that_differ_only_in_case_get_no_mark() {
    let marked = |names: [&str; 2]| {
        let files: Vec<(String, String)> = names
            .iter()
            .map(|name| {
                let file = skip::read(Path::new("."), name, CI).unwrap();
                let plan = file.plan(&both(), Os::Linux, "main");
                let text = file.edit(CI, &plan, "main").unwrap();
                (name.to_string(), text)
            })
            .collect();
        let now = skip::Now {
            config: &both(),
            here: Os::Linux.into(),
            default: "main",
            fails: &|_| None,
            changed: &[],
            there: &[],
        };
        let all = skip::judge(Path::new("."), &files, &now);
        all.iter().filter(|v| v.runs.is_none()).count()
    };
    assert_eq!(marked(["ci.yml", "b.yml"]), 4);
    assert_eq!(marked(["ci.yml", "CI.yml"]), 0);
}

// ---------------------------------------------------------------------------------------------
// Commands, version files and what a job leaves behind

/// `CI` with `step` in place of the install of the job `test`.
fn with_step(step: &str) -> String {
    CI.replace("      - run: npm ci\n", step)
}

fn with_run(run: &str) -> String {
    with_step(&format!("      - run: '{}'\n", run.replace('\'', "''")))
}

/// The same as [`plan`], in a repo with these files.
fn plan_in(files: &[(&str, &str)], text: &str, config: &Config) -> (BTreeSet<String>, String) {
    let fx = preci_testkit::fixture("empty");
    for (file, content) in files {
        fx.write(file, content);
    }
    plan_at(fx.dir.path(), text, config)
}

fn plan_at(root: &Path, text: &str, config: &Config) -> (BTreeSet<String>, String) {
    let file = skip::read(root, "ci.yml", text).unwrap();
    let mut yes = BTreeSet::new();
    let mut why = String::new();
    for (id, planned) in file.plan(config, Os::Linux, "main") {
        match planned {
            Planned::Skipped { .. } => drop(yes.insert(id)),
            other => why.push_str(&format!("{id}: {other:?}\n")),
        }
    }
    (yes, why)
}

/// What a push gets that changes `changed`: the jobs with a mark, and why the others have none.
fn marked(text: &str, changed: &[&str]) -> (BTreeSet<String>, String) {
    let changed: Vec<String> = changed.iter().map(|c| c.to_string()).collect();
    let now = skip::Now {
        config: &both(),
        here: Os::Linux.into(),
        default: "main",
        fails: &|_| None,
        changed: &changed,
        there: &[],
    };
    let files = [("ci.yml".to_string(), text.to_string())];
    let all = skip::judge(Path::new("."), &files, &now);
    let yes = all.iter().filter(|v| v.runs.is_none());
    let why = all.iter().filter_map(|v| v.runs.clone());
    (
        yes.map(|v| v.job.clone()).collect(),
        why.collect::<Vec<_>>().join("\n"),
    )
}

/// `text` as `preci hosted` writes it.
fn prepared(text: &str) -> String {
    let file = read(text);
    let plan = file.plan(&both(), Os::Linux, "main");
    file.edit(text, &plan, "main").unwrap()
}

/// A command can fail by its arguments. Only a few are known not to depend on this repo.
#[test]
fn a_command_that_can_fail_needs_a_check_here() {
    for run in [
        "sha256sum -c sums.txt",
        "shasum -a 256 -c sums.txt",
        "sort -c words.txt",
        "ls dist/index.js",
        "cat dist/x",
        "readlink -e x",
        "pip install packages/core",
        "pip install lib/",
        "pip install .",
        "pip install -e packages/core",
        "pip install core-1.0-py3-none-any.whl",
        "pip install --find-links wheels core",
        "uv pip install -e packages/core",
        "uv sync",
        "npm link ./web",
        "npm install",
        "npm install -g ./web",
        "npm install -g acme/web",
        "npm install -g web.tgz",
        "npm ci --prefix web",
        "yarn install",
        "cargo install --path=backend",
        "cargo install --path backend",
        "go install ./...",
        "go install tool",
        "rustup toolchain link mine target/x",
        "sudo apt-get install -y ./x.deb",
        "sudo cp a b",
        "mkdir dist",
        "echo \"MODE=1\" >> $GITHUB_ENV",
        "echo \"::add-path::bin\"",
        "npm ci || true",
        "npm ci; ls dist",
        "npm ci && ls dist",
        "git --version",
        "node --version",
    ] {
        let text = with_run(run);
        let (yes, why) = plan(&text, &both(), Os::Linux);
        assert!(!yes.contains("test"), "{run}");
        let first = run.split([' ', ';']).next().unwrap();
        assert!(why.contains(first), "{run}: {why}");
        // In one step with the check, too.
        let block = CI.replace(
            "- run: npm test",
            &format!("- run: |\n          npm test\n          {run}"),
        );
        assert!(
            !plan(&block, &both(), Os::Linux).0.contains("test"),
            "{run}"
        );
    }
    // With a check for it, it is covered.
    let more = config("  test:\n    run: [npm, test]\n  built:\n    run: [ls, dist/index.js]\n");
    let (yes, why) = plan(&with_run("ls dist/index.js"), &more, Os::Linux);
    assert!(yes.contains("test"), "{why}");
}

#[test]
fn an_install_from_a_registry_needs_no_check() {
    for run in [
        "npm ci",
        "npm ci --no-audit --ignore-scripts",
        "npm install -g typescript@3 @scope/tool",
        "corepack enable",
        "pnpm install --frozen-lockfile",
        "yarn install --immutable",
        "bun install --frozen-lockfile",
        "pip install --upgrade pip",
        "python -m pip install django==3.2 'black[d]'",
        "uv pip install --system ruff",
        "cargo install cargo-nextest --locked --version 0.9.1",
        "go install honnef.co/go/tools/cmd/staticcheck@latest",
        "go mod download",
        "rustup default 1.80",
        "rustup component add clippy rustfmt",
        "sudo apt-get update && sudo apt-get install -y --no-install-recommends libssl-dev g++",
        "mkdir -p out/logs",
        "echo Hello there",
    ] {
        let (yes, why) = plan(&with_run(run), &both(), Os::Linux);
        assert!(yes.contains("test"), "{run}: {why}");
    }
    let lines = with_step(
        "      - run: |\n          # the tools\n          sudo apt-get install -y \\\n            libssl-dev\n          mkdir -p out\n",
    );
    let (yes, why) = plan(&lines, &both(), Os::Linux);
    assert!(yes.contains("test"), "{why}");
}

/// An install runs scripts of the repo itself, and a push can break them.
#[test]
fn an_install_that_runs_code_of_this_repo_is_no_install_from_a_registry() {
    let root = |scripts: &str| format!("{{\"scripts\": {{{scripts}}}}}");
    let script = "\"postinstall\": \"node build.js\"";
    let web = r#"{"workspaces": ["web"]}"#;
    let npm = with_run("npm ci");
    let pip = with_run("pip install -r requirements.txt");
    type Case<'a> = (&'a str, &'a str, Vec<(&'a str, String)>, bool);
    let cases: Vec<Case> = vec![
        (
            "no script",
            &npm,
            vec![("package.json", root("\"build\": \"x\""))],
            true,
        ),
        (
            "a script",
            &npm,
            vec![("package.json", root(script))],
            false,
        ),
        (
            "husky",
            &npm,
            vec![("package.json", root("\"prepare\": \"husky\""))],
            true,
        ),
        (
            "a script of a workspace",
            &npm,
            vec![
                ("package.json", web.into()),
                ("web/package.json", root(script)),
            ],
            false,
        ),
        (
            "a workspace without one",
            &npm,
            vec![("package.json", web.into()), ("web/package.json", root(""))],
            true,
        ),
        (
            "something to compile",
            &npm,
            vec![("package.json", root("")), ("binding.gyp", "{}".into())],
            false,
        ),
        (
            "a name",
            &pip,
            vec![(
                "requirements.txt",
                "flask>=2 # web\nx[y]==1; python_version > '3'\n".into(),
            )],
            true,
        ),
        (
            "a folder",
            &pip,
            vec![("requirements.txt", "./packages/core\n".into())],
            false,
        ),
        (
            "a folder without a dot",
            &pip,
            vec![("requirements.txt", "packages/core\n".into())],
            false,
        ),
        (
            "itself",
            &pip,
            vec![("requirements.txt", "-e .\n".into())],
            false,
        ),
        (
            "a file",
            &pip,
            vec![("requirements.txt", "core @ file:///x\n".into())],
            false,
        ),
    ];
    for (what, text, files, skips) in cases {
        let files: Vec<(&str, &str)> = files.iter().map(|(f, t)| (*f, t.as_str())).collect();
        let (yes, why) = plan_in(&files, text, &both());
        assert_eq!(yes.contains("test"), skips, "{what}: {why}");
    }
    let quiet = with_run("npm ci --ignore-scripts");
    let files = root(script);
    let (yes, why) = plan_in(&[("package.json", &files)], &quiet, &both());
    assert!(yes.contains("test"), "{why}");
}

/// Nobody knows then what the install runs, and a push can break it.
#[test]
fn a_package_file_that_cannot_be_read_needs_github() {
    let top = ("package.json", r#"{"workspaces": ["apps/*"]}"#);
    let web = ("apps/web/package.json", "{}");
    let npm = with_run("npm ci");
    let in_web = with_step("      - run: npm ci\n        working-directory: apps/web\n");
    let yarn = ".yarnrc.yml";
    let pnpm = "pnpm-workspace.yaml";
    let cases = [
        ("the package", &npm, vec![top], top.0),
        ("another package", &npm, vec![top, web], web.0),
        ("the one at the top", &in_web, vec![top, web], top.0),
        ("yarn", &npm, vec![top, (yarn, "nodeLinker: x\n")], yarn),
        ("pnpm", &npm, vec![top, (pnpm, "packages: []\n")], pnpm),
    ];
    let mut skipped = vec![];
    for (what, text, files, locked) in cases {
        let fx = preci_testkit::fixture("empty");
        for (file, content) in &files {
            fx.write(file, content);
        }
        let root = fx.dir.path();
        let (yes, why) = plan_at(root, text, &both());
        assert!(yes.contains("test"), "{what}: {why}");
        {
            let _held = preci_testkit::hold(&root.join(locked));
            let (yes, why) = plan_at(root, text, &both());
            let named = format!("preci can't read `{locked}`, which the install reads");
            if yes.contains("test") || !why.contains(&named) {
                skipped.push(format!("{what}, locked: {yes:?} {why}"));
            }
        }
        std::fs::write(root.join(locked), b"{\"name\": \"caf\xe9\"}").unwrap();
        let (yes, why) = plan_at(root, text, &both());
        if yes.contains("test") {
            skipped.push(format!("{what}, no UTF-8: {why}"));
        }
    }
    assert!(skipped.is_empty(), "{skipped:#?}");
}

/// Of a closed folder only one that git has something in: see `locked.rs`.
#[cfg(unix)]
#[test]
fn a_closed_folder_that_may_have_a_package_needs_github() {
    let fx = preci_testkit::fixture("empty");
    fx.write("package.json", r#"{"workspaces": ["apps/*"]}"#);
    fx.write("apps/web/package.json", "{}");
    let root = fx.dir.path();
    let skips = || plan_at(root, &with_run("npm ci"), &both());
    let closed = || preci_testkit::hold(&root.join("apps/web"));
    {
        let _held = closed();
        let (yes, why) = skips();
        assert!(yes.contains("test"), "{why}");
    }
    let mut git = preci_testkit::sandboxed("git");
    git.current_dir(root).args(["add", "apps"]);
    assert!(git.status().unwrap().success());
    let _held = closed();
    let (yes, why) = skips();
    assert!(!yes.contains("test") && why.contains("apps/web"), "{why}");
}

/// Only a range, a tag and another name in the registry are surely no code of this repo.
#[test]
fn a_package_that_may_not_be_from_a_registry_needs_github() {
    let install = ["npm ci", "pnpm install", "yarn install --immutable"];
    let ask = |run: &str, files: &[(&str, &str)]| {
        let (yes, why) = plan_in(files, &with_run(run), &both());
        (yes.contains("test"), why)
    };
    // What `npm ci` of the fourth review failed on.
    let script = r#"{"scripts": {"postinstall": "node build.js"}}"#;
    let own = r#"{"dependencies": {"x": "./packages/x"}}"#;
    for run in install {
        let files = [("package.json", own), ("packages/x/package.json", script)];
        let (skips, why) = ask(run, &files);
        assert!(!skips && why.contains("./packages/x"), "{run}: {why}");
    }
    for (value, good) in [
        ("1.2.3", true),
        ("^1.2.0-beta.1", true),
        (">= 1.2 <3 || ~4.x", true),
        ("1.0 - 2.0", true),
        ("*", true),
        ("", true),
        ("latest", true),
        ("npm:react@^18", true),
        ("npm:@a/b@1.x || 2", true),
        ("./packages/x", false),
        ("../x", false),
        (".", false),
        ("/x", false),
        ("~/x", false),
        ("C:/x", false),
        ("packages/x", false),
        ("x.tgz", false),
        ("file:x", false),
        ("link:x", false),
        ("portal:x", false),
        ("workspace:*", false),
        ("catalog:", false),
        ("npm:react", false),
        ("npm:./x@1", false),
        ("acme/x", false),
        ("git+ssh://git@example.com/x.git", false),
        ("https://example.com/x.tgz", false),
        ("patch:x@1#./x.patch", false),
        ("$x", false),
    ] {
        let text = format!("{{\"devDependencies\": {{\"x\": \"{value}\"}}}}");
        let (skips, why) = ask("npm ci", &[("package.json", &text)]);
        assert_eq!(skips, good, "{value:?}: {why}");
    }
    for text in [
        r#"{"dependencies": {"x": "\u002e/x"}}"#,
        r#"{"optionalDependencies": {"x": "./x"}}"#,
        r#"{"peerDependencies": {"x": "./x"}}"#,
        r#"{"overrides": {"a": {"b": {".": "1", "x": "./x"}}}}"#,
        r#"{"resolutions": {"a/x": "./x"}}"#,
        r#"{"pnpm": {"overrides": {"x": "./x"}}}"#,
        r#"{"pnpm": {"packageExtensions": {"a": {"dependencies": {"x": "./x"}}}}}"#,
        r#"{"pnpm": {"patchedDependencies": {"x@1": "tools/x.patch"}}}"#,
        r#"{"patchedDependencies": {"x@1": "tools/x.patch"}}"#,
    ] {
        for run in install.into_iter().chain(["npm ci --ignore-scripts"]) {
            let (skips, why) = ask(run, &[("package.json", text)]);
            assert!(
                !skips && why.contains("package.json"),
                "{run} {text}: {why}"
            );
        }
    }
    // Such a patch is one of the files that keep the job when they change.
    let patched = r#"{"pnpm": {"patchedDependencies": {"x@1": "patches/x.patch"}}}"#;
    let (skips, why) = ask("pnpm install", &[("package.json", patched)]);
    assert!(skips, "{why}");
    for (file, text) in [
        ("pnpm-workspace.yaml", "overrides:\n  x: ./x\n"),
        (
            "pnpm-workspace.yaml",
            "patchedDependencies:\n  x@1: tools/x.patch\n",
        ),
        (
            ".yarnrc.yml",
            "packageExtensions:\n  a@*:\n    dependencies:\n      x: ./x\n",
        ),
    ] {
        let (skips, why) = ask("pnpm install", &[("package.json", "{}"), (file, text)]);
        assert!(!skips && why.contains(file), "{file}: {why}");
    }
    // A package of the workspace takes it.
    let files = [
        ("package.json", r#"{"workspaces": ["web"]}"#),
        ("web/package.json", r#"{"dependencies": {"x": "../x"}}"#),
    ];
    let (skips, why) = ask("npm ci", &files);
    assert!(!skips && why.contains("web/package.json"), "{why}");
}

/// The hash of a yes also has what puts the tools there, and the content of version files.
#[test]
fn a_claim_is_about_what_prepares_the_job() {
    let node = "      - uses: actions/setup-node@v4\n        with: {node-version-file: .nvmrc}\n      - run: npm ci\n";
    let python = "      - uses: actions/setup-python@v5\n      - run: npm ci\n";
    let pnpm = "      - uses: pnpm/action-setup@v4\n      - run: npm ci\n";
    let php = "      - uses: shivammathur/setup-php@v2\n      - run: npm ci\n";
    let poetry = "      - uses: actions/setup-python@v5\n        with: {python-version-file: pyproject.toml}\n      - run: npm ci\n";
    let rust = |version: &str| with_run(&format!("rustup default {version}"));
    let own = |env: &str| with_step(&format!("      - run: npm ci\n        env: {{{env}}}\n"));
    type Files<'a> = &'a [(&'a str, &'a str)];
    let pm = |v: &str, more: &str| format!("{{\"packageManager\": \"pnpm@{v}\"{more}}}");
    let (pm9, pm8, pm9more) = (
        pm("9.0.0", ""),
        pm("8.0.0", ""),
        pm("9.0.0", ", \"dependencies\": {}"),
    );
    let f9 = [("package.json", pm9.as_str())];
    let f8 = [("package.json", pm8.as_str())];
    let f9more = [("package.json", pm9more.as_str())];
    type Case<'a> = (&'a str, String, Files<'a>, String, Files<'a>, bool);
    let cases: Vec<Case> = vec![
        ("the same", rust("1.80"), &[], rust("1.80"), &[], true),
        ("a command", rust("1.80"), &[], rust("1.20"), &[], false),
        ("its variables", own("A: 1"), &[], own("A: 2"), &[], false),
        (
            "a named file",
            with_step(node),
            &[(".nvmrc", "20\n")],
            with_step(node),
            &[(".nvmrc", "8\n")],
            false,
        ),
        (
            "its line ends",
            with_step(node),
            &[(".nvmrc", "20\n")],
            with_step(node),
            &[(".nvmrc", "20\r\n")],
            true,
        ),
        (
            "a default file",
            with_step(python),
            &[(".python-version", "3.12")],
            with_step(python),
            &[(".python-version", "3.7")],
            false,
        ),
        (
            "a new default file",
            with_step(python),
            &[],
            with_step(python),
            &[(".python-version", "3.7")],
            false,
        ),
        (
            "the package manager",
            with_step(pnpm),
            &f9,
            with_step(pnpm),
            &f8,
            false,
        ),
        (
            "something else in that file",
            with_step(pnpm),
            &f9,
            with_step(pnpm),
            &f9more,
            true,
        ),
        (
            "the platform of Composer",
            with_step(php),
            &[(
                "composer.json",
                r#"{"config": {"platform": {"php": "8.3"}}}"#,
            )],
            with_step(php),
            &[(
                "composer.json",
                r#"{"config": {"platform": {"php": "7.4"}}}"#,
            )],
            false,
        ),
        (
            "the Python of Poetry",
            with_step(poetry),
            &[(
                "pyproject.toml",
                "[tool.poetry.dependencies]\npython = \"3.12\"\n",
            )],
            with_step(poetry),
            &[(
                "pyproject.toml",
                "[tool.poetry.dependencies]\npython = \"3.7\"\n",
            )],
            false,
        ),
        (
            "another package of Poetry",
            with_step(poetry),
            &[(
                "pyproject.toml",
                "[tool.poetry.dependencies]\npython = \"3.12\"\n",
            )],
            with_step(poetry),
            &[(
                "pyproject.toml",
                "[tool.poetry.dependencies]\npython = \"3.12\"\nflask = \"^3\"\n",
            )],
            true,
        ),
    ];
    for (what, before, files, after, new, counts) in cases {
        let ask = |text: &str, files: Files, checks: &Config| {
            let fx = preci_testkit::fixture("empty");
            for (file, content) in files {
                fx.write(file, content);
            }
            let file = skip::read(fx.dir.path(), "ci.yml", text).unwrap();
            let plan = file.plan(checks, Os::Windows, "main");
            plan.into_iter().find(|(id, _)| id == "test").unwrap().1
        };
        let step = match ask(&before, files, &both()) {
            Planned::OtherSystem { claims, .. } => claims[0].step.clone(),
            other => panic!("{what}: {other:?}"),
        };
        let said = config(&format!(
            "  test:\n    run: [npm, test]\n    replaces: [\"{step}\"]\n"
        ));
        let now = ask(&after, new, &said);
        assert_eq!(
            matches!(now, Planned::Skipped { .. }),
            counts,
            "{what}: {now:?}"
        );
    }
}

/// Nobody has to name these files: the action looks for them.
#[test]
fn a_version_file_that_an_action_reads_by_itself_needs_github() {
    for (uses, file) in [
        ("ruby/setup-ruby@v1", ".ruby-version"),
        ("ruby/setup-ruby@v1", ".tool-versions"),
        ("actions/setup-python@v5", ".python-version"),
        ("oven-sh/setup-bun@v2", "package.json"),
        ("pnpm/action-setup@v4", "package.json"),
        ("actions/setup-dotnet@v4", "global.json"),
        ("astral-sh/setup-uv@v6", "uv.toml"),
        ("astral-sh/setup-uv@v6", "pyproject.toml"),
        ("astral-sh/setup-uv@v6", ".python-version"),
        ("shivammathur/setup-php@v2", ".php-version"),
        ("shivammathur/setup-php@v2", "composer.json"),
        ("shivammathur/setup-php@v2", "composer.lock"),
        ("bazel-contrib/setup-bazel@0.15.0", ".bazelversion"),
    ] {
        let text = prepared(&with_step(&format!("      - uses: {uses}\n")));
        assert!(marked(&text, &["src/a.txt"]).0.contains("test"), "{uses}");
        let (yes, why) = marked(&text, &[file]);
        assert!(
            !yes.contains("test") && why.contains(file),
            "{uses} {file}: {why}"
        );
    }
}

/// The same for an action that is a check itself.
#[test]
fn a_file_that_a_checking_action_reads_by_itself_needs_github() {
    let text = CI.replace(
        "- run: npm run lint",
        "- uses: golangci/golangci-lint-action@v8",
    );
    let file = read(&text);
    let checks = config("  lint:\n    run: [golangci-lint, run]\n");
    let plan = file.plan(&checks, Os::Linux, "main");
    let text = file.edit(&text, &plan, "main").unwrap();
    for (file, skips) in [("src/a.txt", true), ("go.mod", false)] {
        let changed = [file.to_string()];
        let now = skip::Now {
            config: &checks,
            here: Os::Linux.into(),
            default: "main",
            fails: &|_| None,
            changed: &changed,
            there: &[],
        };
        let files = [("ci.yml".to_string(), text.clone())];
        let all = skip::judge(Path::new("."), &files, &now);
        let lint = all.iter().find(|v| v.job == "lint").unwrap();
        assert_eq!(lint.runs.is_none(), skips, "{file}: {:?}", lint.runs);
    }
}

/// `npm ci` applies these.
#[test]
fn a_changed_patch_or_hook_of_an_install_needs_github() {
    let text = prepared(CI);
    assert!(marked(&text, &["src/patches.ts"]).0.contains("test"));
    for file in [
        "patches/react.patch",
        "web/patches/react.patch",
        ".pnpmfile.cjs",
        ".yarn/plugins/x.cjs",
    ] {
        let (yes, why) = marked(&text, &[file]);
        assert!(!yes.contains("test") && why.contains(file), "{file}: {why}");
    }
}

/// A later job would take the files of an older commit from the cache, and be green.
#[test]
fn a_job_that_hands_something_on_keeps_running() {
    let after = |step: &str| {
        with_step(step).replace(
            "  lint:\n    runs-on",
            "  lint:\n    needs: test\n    runs-on",
        )
    };
    let cache = |uses: &str| {
        format!(
            "      - uses: {uses}\n        with:\n          path: dist\n          key: dist-${{{{ github.sha }}}}\n"
        )
    };
    for step in [
        cache("actions/cache@v4"),
        cache("actions/upload-artifact@v4").replace("          key: dist-${{ github.sha }}\n", ""),
        "      - uses: swatinem/rust-cache@v2\n".into(),
        "      - uses: actions/setup-node@v4\n        with: {cache: npm}\n".into(),
    ] {
        let (yes, why) = plan(&after(&step), &both(), Os::Linux);
        assert!(
            !yes.contains("test") && why.contains("lint"),
            "{step}: {why}"
        );
        // Nobody waits for it.
        let (yes, why) = plan(&with_step(&step), &both(), Os::Linux);
        assert!(yes.contains("test"), "{step}: {why}");
    }
    // By itself for npm, and one cache that is on is enough.
    let node = after("      - uses: actions/setup-node@v5\n");
    let bazel = after(
        "      - uses: bazel-contrib/setup-bazel@0.15.0\n        with: {bazelisk-cache: true, disk-cache: false}\n",
    );
    for (text, manager, runs) in [
        (&node, "npm@10.1.0", true),
        (&node, "pnpm@9.0.0", false),
        (&bazel, "npm@10.1.0", true),
    ] {
        let package = format!("{{\"packageManager\": \"{manager}\"}}");
        let (yes, why) = plan_in(&[("package.json", &package)], text, &both());
        assert_eq!(!yes.contains("test"), runs, "{manager}: {why}");
    }
    let (yes, why) = plan(&after("      - run: npm ci\n"), &both(), Os::Linux);
    assert!(yes.contains("test"), "{why}");
}

/// A badly resolved merge can leave the condition of one job inside the one of another.
#[test]
fn a_mark_inside_the_own_part_of_a_condition_is_never_set() {
    let text = prepared(CI);
    let of = |job: &str| {
        let end = format!(":ci.yml/{job};");
        let line = text.lines().find(|l| l.contains(&end)).unwrap();
        let inner = line.trim().strip_prefix("if: ${{ ").unwrap();
        inner.split(" }}").next().unwrap().to_string()
    };
    let (test, lint) = (of("test"), of("lint"));
    let mixed = text.replacen(
        &format!("${{{{ {test} }}}}"),
        &format!("${{{{ ({lint}) && ({test}) }}}}"),
        1,
    );
    assert_ne!(mixed, text);
    let (yes, why) = marked(&mixed, &["package.json"]);
    assert!(yes.is_empty(), "{yes:?}");
    let line = mixed
        .lines()
        .position(|l| l.contains(&format!("({lint}) && (")))
        .unwrap()
        + 1;
    assert!(why.contains(&format!("line {line}")), "{line}: {why}");
}

/// A bigger runner has the name that its owner gave it, and any image.
#[test]
fn only_the_names_that_github_gives_say_what_a_runner_is() {
    for name in [
        "windows-my-gpu-pool",
        "ubuntu-gpu",
        "ubuntu-latest-8-cores",
        "macos-ours",
        "ubuntu-slim",
    ] {
        let text = CI.replace("ubuntu-latest", name);
        for here in [Os::Linux, Os::Windows, Os::Macos] {
            let (yes, why) = plan(&text, &both(), here);
            assert!(yes.is_empty() && why.contains("runner"), "{name}: {why}");
        }
    }
    for (name, here) in [
        ("ubuntu-24.04", Os::Linux),
        ("windows-2025", Os::Windows),
        ("macos-15", Os::Macos),
        ("macos-latest-xlarge", Os::Macos),
    ] {
        let text = CI.replace("ubuntu-latest", name);
        assert!(!plan(&text, &both(), here).0.is_empty(), "{name}");
    }
}
