//! Org policy for evals, build hosts, conditions and quarantined tests.

use std::collections::BTreeMap;

use preci_core::config::{CheckKind, Config, OnInconclusive, Where, parse_config};
use preci_core::policy::{Effective, PolicySet, effective};
use preci_core::repo_name::RepoName;

const DAY: i64 = 24 * 60 * 60;
/// 2026-12-22 00:00 UTC.
const TODAY: i64 = 20_809 * DAY;
const HEAD: &str = "name: acme\nallow: [[npm]]\n";

fn read(files: &[(&str, &str)]) -> Result<PolicySet, Vec<String>> {
    let files = files
        .iter()
        .map(|(path, yaml)| {
            let head = if *path == "org.yml" { HEAD } else { "" };
            (path.to_string(), format!("{head}{yaml}"))
        })
        .collect();
    PolicySet::from_files(&files).map_err(|e| e.problems)
}

fn policy(files: &[(&str, &str)]) -> PolicySet {
    read(files).unwrap_or_else(|e| panic!("policy parses: {e:#?}"))
}

fn preci_yml(yaml: &str) -> Config {
    let org = "org: {server: 'https://preci.acme.test', bundle_keys: ['ed25519:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=']}\n";
    parse_config(&format!("{org}{yaml}")).unwrap_or_else(|e| panic!("{e}\n{yaml}"))
}

fn of(set: &PolicySet, repo: &str, yaml: &str) -> Effective {
    let repo = RepoName::parse(repo).expect("names a repo");
    effective(set, &repo, &preci_yml(yaml)).expect("names are known")
}

fn app(set: &PolicySet, yaml: &str) -> Effective {
    of(set, "acme/app", yaml)
}

#[track_caller]
fn assert_one(messages: &[String], parts: &[&str]) {
    assert_eq!(messages.len(), 1, "{messages:#?}");
    for part in parts {
        assert!(messages[0].contains(part), "no {part} in: {}", messages[0]);
    }
}

fn none() -> Vec<String> {
    Vec::new()
}

const TEST: &str = "checks: {test: {run: [npm, test]}}";

/// The check `answers` with these settings in its `eval` block.
fn eval(settings: &str, rest: &str) -> String {
    format!(
        "checks: {{answers: {{run: [npm, run, eval], kind: eval, eval: {{{settings}}}{rest}}}}}"
    )
}

/// Every setting is away from its default.
const EVAL: [(&str, &str); 9] = [
    ("tool", "promptfoo"),
    ("output", "out.json"),
    ("trials", "10"),
    ("confidence", "99"),
    ("max_drop", "2"),
    ("min_score", "70"),
    ("on_inconclusive", "fail"),
    ("budget", "{tokens: 5000, usd: '2.50'}"),
    ("prices", "{small: {input: '3.00', output: '15.00'}}"),
];

/// [`EVAL`] with one setting changed, or left out when `value` is empty.
fn with(field: &str, value: &str) -> String {
    let settings: Vec<String> = EVAL
        .iter()
        .map(|(name, old)| (*name, if *name == field { value } else { old }))
        .filter(|(_, value)| !value.is_empty())
        .map(|(name, value)| format!("{name}: {value}"))
        .collect();
    settings.join(", ")
}

#[test]
fn phase2_effective_hash_unchanged() {
    // The same input and literal as in `config_phase3.rs`, from before Phase 3.
    let org = "org: {server: 'https://preci.acme.test', bundle_keys: ['ed25519:11qYAYKxCrfVS/7TyWQHOg7hcvPapiMlrwIaaPcHURo=']}
setup: [npm ci]
hosted:
  - { id: ci.yml/test, leg: windows-latest, name: test (windows-latest), os: windows, toolchain: { node: '22' } }
checks:
  test: { run: [npm, test], kind: test, timeout: 90s, replaces: [ci.yml/test] }
  e2e: { run: [npm, run, e2e], where: remote, required: false }
";
    let base = parse_config(org).expect("parses");
    let rules = "stage: enforce\nprotected: ['ci/**']\nchecks: {lint: {run: [npm, run, lint], kind: lint}}\n";
    let repo = RepoName::parse("acme/app").expect("names a repo");
    let hash = |extra: &[(&str, &str)]| {
        let mut files = vec![("org.yml", rules)];
        files.extend(extra);
        effective(&policy(&files), &repo, &base)
            .expect("merges")
            .hash()
    };
    let before = "4a26194ab5aa3547d0a6c66131669ceadbbe2d4a23289071fb5af80a1c1f6b5c";
    assert_eq!(hash(&[]), before);
    let entry = |repo: &str| {
        format!(
            "quarantine: [{{repo: {repo}, check: lint, test: a, until: 2027-01-05, reason: r}}]"
        )
    };
    assert_eq!(hash(&[("quarantine.yml", &entry("other"))]), before);
    assert_ne!(hash(&[("quarantine.yml", &entry("app"))]), before);
}

#[test]
fn lower_layer_cannot_add_a_condition() {
    let set = policy(&[("org.yml", TEST)]);
    let yaml = "checks: {test: {run: [npm, test], when: 'false'}}";
    let got = app(&set, yaml);
    assert_eq!(got.config.checks["test"].when, None);
    assert!(got.config.checks["test"].required);
    assert_one(
        &got.notes,
        &[
            ".preci.yml",
            "`test`",
            "`when`",
            "org.yml",
            "`preci propose`",
        ],
    );
    for (file, head) in [("repos/app.yml", ""), ("teams/a.yml", "repos: [app]\n")] {
        let set = policy(&[("org.yml", TEST), (file, &format!("{head}{yaml}"))]);
        assert_one(
            &set.problems(),
            &[file, "`test`", "`when`", "org.yml", "`preci policy check`"],
        );
        assert_eq!(app(&set, "").config.checks["test"].when, None);
    }

    // Another condition than the org's is refused too. Leaving it out keeps the org's.
    let own = "checks: {test: {run: [npm, test], when: 'files.size() > 0'}}";
    let set = policy(&[("org.yml", own)]);
    let got = app(&set, yaml);
    assert_eq!(
        got.config.checks["test"].when.as_deref(),
        Some("files.size() > 0")
    );
    assert_eq!(got.notes.len(), 1);
    let got = app(&set, TEST);
    assert!(got.config.checks["test"].when.is_some());
    assert_eq!(got.notes, none());

    let open = "checks: {test: {run: [npm, test], overridable: [when]}}";
    let got = app(&policy(&[("org.yml", open)]), yaml);
    assert_eq!(got.config.checks["test"].when.as_deref(), Some("false"));
    assert_eq!(got.notes, none());
}

#[test]
fn lower_layer_cannot_move_a_check_to_a_host() {
    let set = policy(&[("org.yml", TEST)]);
    let got = app(&set, "checks: {test: {run: [npm, test], where: host}}");
    assert_eq!(got.config.checks["test"].r#where, Where::Local);
    assert_one(&got.notes, &["`test`", "`where`", "org.yml"]);

    // Asking for labels that no host has would keep the check from ever running.
    let hosted = "checks: {test: {run: [npm, test], where: host, host: {labels: [big]}}}";
    let moved = "checks: {test: {run: [npm, test], where: host, host: {labels: [none]}}}";
    let set = policy(&[("org.yml", hosted)]);
    let got = app(&set, moved);
    let host = got.config.checks["test"].host.clone().expect("is kept");
    assert_eq!(host.labels, ["big"]);
    assert_one(
        &got.notes,
        &[
            ".preci.yml",
            "`test`",
            "`host`",
            "org.yml",
            "`preci propose`",
        ],
    );
    let set = policy(&[("org.yml", hosted), ("repos/app.yml", moved)]);
    assert_one(&set.problems(), &["repos/app.yml", "`host`", "org.yml"]);

    let open = hosted.replace("where: host", "where: host, overridable: [host]");
    let got = app(&policy(&[("org.yml", &open)]), moved);
    let host = got.config.checks["test"].host.clone().expect("is set");
    assert_eq!(host.labels, ["none"]);
}

#[test]
fn a_host_block_that_does_nothing_is_pointed_out() {
    let idle = "checks: {test: {run: [npm, test], host: {labels: [big]}}}";
    let set = policy(&[("org.yml", idle)]);
    assert_eq!(set.problems(), none());
    assert_one(&set.notes(), &["org.yml", "`test`", "`where: host`"]);
    assert_eq!(app(&set, "").notes, none(), "not the repo's business");
    let got = app(&policy(&[("org.yml", "")]), idle);
    assert_one(&got.notes, &[".preci.yml", "`test`", "`where: host`"]);
}

#[test]
fn lower_layer_cannot_loosen_an_eval() {
    let org = eval(&with("", ""), "");
    let set = policy(&[("org.yml", &org)]);
    let approved = app(&set, "").config.checks["answers"].clone();
    for (field, value, named) in [
        ("tool", "cases", "`eval.tool` from promptfoo to cases"),
        (
            "output",
            "old.json",
            "`eval.output` from out.json to old.json",
        ),
        ("trials", "1", "`eval.trials` from 10 to 1"),
        // Left out means the default, and that is a change as well.
        ("trials", "", "`eval.trials` from 10 to 3"),
        ("confidence", "80", "`eval.confidence` from 99 to 80"),
        ("max_drop", "50", "`eval.max_drop` from 2 to 50"),
        ("min_score", "10", "`eval.min_score` from 70 to 10"),
        (
            "on_inconclusive",
            "warn",
            "`eval.on_inconclusive` from fail to warn",
        ),
        (
            "budget",
            "{tokens: 9000}",
            "`eval.budget.tokens` from 5000 to 9000",
        ),
        ("budget", "{usd: '9.00'}", "`eval.budget.usd` from 2.5 to 9"),
        (
            "prices",
            "{small: {input: '0.01', output: '0.01'}}",
            "`eval.prices`",
        ),
    ] {
        let lower = eval(&with(field, value), "");
        let got = app(&set, &lower);
        assert_eq!(got.config.checks["answers"], approved, "{field}: {value}");
        assert_one(
            &got.notes,
            &[
                ".preci.yml",
                "`answers`",
                named,
                "org.yml",
                "`preci propose`",
            ],
        );
        let set = policy(&[("org.yml", &org), ("repos/app.yml", &lower)]);
        assert_one(
            &set.problems(),
            &["repos/app.yml", "`answers`", named, "`preci policy check`"],
        );
    }

    // Repeating the check without its eval changes nothing.
    let got = app(&set, "checks: {answers: {run: [npm, run, eval]}}");
    assert_eq!(got.config.checks["answers"], approved);
    assert_eq!(got.notes, none());

    // With permission the whole block counts, without the caps it doesn't repeat.
    let open = eval(&with("", ""), ", overridable: [eval]");
    let got = app(
        &policy(&[("org.yml", &open)]),
        &eval("tool: cases, budget: {tokens: 9000}", ""),
    );
    assert_eq!(got.notes, none());
    let spec = got.config.checks["answers"].eval.clone().expect("is set");
    assert_eq!(spec.budget.tokens, Some(9000));
    assert_eq!((spec.budget.micro_usd, spec.min_score), (None, None));
}

#[test]
fn a_change_to_or_from_an_eval_needs_both_fields() {
    let as_test = "checks: {answers: {run: [npm, run, eval], kind: test}}";
    let settings = "tool: cases, budget: {tokens: 5}";
    for (open, moves) in [
        ("", false),
        ("kind", false),
        ("eval", false),
        ("kind, eval", true),
    ] {
        let rest = format!(", overridable: [{open}]");
        let got = app(&policy(&[("org.yml", &eval(settings, &rest))]), as_test);
        let check = &got.config.checks["answers"];
        assert_eq!(check.kind == CheckKind::Test, moves, "{open}");
        assert_eq!(check.eval.is_none(), moves, "{open}");
        assert_eq!(got.notes.is_empty(), moves, "{open}: {:#?}", got.notes);

        let org = as_test.replace("kind: test", &format!("kind: test{rest}"));
        let got = app(&policy(&[("org.yml", &org)]), &eval(settings, ""));
        let check = &got.config.checks["answers"];
        assert_eq!(check.kind == CheckKind::Eval, moves, "{open}");
        assert_eq!(check.eval.is_some(), moves, "{open}");
        assert_eq!(got.notes.is_empty(), moves, "{open}: {:#?}", got.notes);
    }
}

#[test]
fn lower_budget_and_stricter_inconclusive_are_allowed() {
    let set = policy(&[("org.yml", &eval("tool: cases, budget: {tokens: 5000}", ""))]);
    let lower = eval(
        "tool: cases, on_inconclusive: fail, budget: {tokens: 100, usd: '1.00'}, prices: {small: {input: '3', output: '3'}}",
        "",
    );
    let got = app(&set, &lower);
    assert_eq!(got.notes, none());
    let spec = got.config.checks["answers"].eval.clone().expect("is set");
    assert_eq!(spec.on_inconclusive, OnInconclusive::Fail);
    assert_eq!(spec.budget.tokens, Some(100));
    assert_eq!(spec.budget.micro_usd, Some(1_000_000));
    assert_eq!(spec.prices.len(), 1, "a dollar budget needs them");

    // A cap that the lower file doesn't name stays.
    let set = policy(&[("org.yml", &eval(&with("", ""), ""))]);
    let got = app(&set, &eval(&with("budget", "{tokens: 100}"), ""));
    let spec = got.config.checks["answers"].eval.clone().expect("is set");
    assert_eq!(spec.budget.tokens, Some(100));
    assert_eq!(spec.budget.micro_usd, Some(2_500_000));
    assert_eq!(got.notes, none());
}

#[test]
fn eval_output_stays_in_its_folder() {
    let away = eval("tool: cases, output: ../good.json, budget: {tokens: 5}", "");
    let set = policy(&[("org.yml", &away)]);
    assert_one(
        &set.problems(),
        &["org.yml", "`answers`", "`eval.output`", "../good.json"],
    );
    let open = eval("tool: cases, budget: {tokens: 5}", ", overridable: [eval]");
    let got = app(&policy(&[("org.yml", &open)]), &away);
    let spec = got.config.checks["answers"].eval.clone().expect("is kept");
    assert_eq!(spec.output, None);
    assert_one(&got.notes, &[".preci.yml", "`eval.output`", "org.yml"]);
}

// ---- quarantine --------------------------------------------------------------

fn entry(repo: &str, check: &str, test: &str, until: &str) -> String {
    format!(
        "quarantine: [{{repo: {repo}, check: {check}, test: '{test}', until: {until}, reason: flaky}}]"
    )
}

fn with_entry(entry: &str) -> PolicySet {
    policy(&[("org.yml", TEST), ("quarantine.yml", entry)])
}

#[test]
fn quarantine_needs_end_date() {
    let org = ("org.yml", TEST);
    let bad = "quarantine: [{repo: app, check: test, test: a, reason: flaky}]";
    let problems = read(&[org, ("quarantine.yml", bad)]).expect_err("no date");
    assert_one(
        &problems,
        &["quarantine.yml", "`until`", "`preci policy check`"],
    );
    for until in [
        "soon",
        "2027-1-5",
        "2027-02-29",
        "2027-13-01",
        "2027-00-10",
        "20270105",
    ] {
        let bad = entry("app", "test", "a", until);
        let problems = read(&[org, ("quarantine.yml", &bad)]).expect_err(until);
        assert_one(&problems, &["quarantine.yml", "until", until]);
    }
}

#[test]
fn quarantine_over_30_days_is_a_problem() {
    let at = |until: &str| with_entry(&entry("app", "test", "a", until));
    assert_eq!(at("2027-01-21").problems_at(TODAY), none());
    let late = at("2027-01-22");
    assert_one(
        &late.problems_at(TODAY),
        &[
            "quarantine.yml",
            "2027-01-22",
            "31 days",
            "`preci policy check`",
        ],
    );
    // If it is signed anyway, it doesn't count.
    assert!(!app(&late, "").quarantined("test", "a", TODAY));
}

#[test]
fn quarantine_ends_after_its_last_day() {
    let set = with_entry(&entry("app", "test", "a › b", "2026-12-23"));
    let got = app(&set, "");
    for (now, counts) in [
        (TODAY, true),
        (TODAY + 2 * DAY - 1, true),
        (TODAY + 2 * DAY, false),
    ] {
        assert_eq!(got.quarantined("test", "a › b", now), counts, "{now}");
        assert_eq!(set.problems_at(now), none(), "an ended entry is no problem");
    }
    // Nor when its check is gone since.
    let old = with_entry(&entry("app", "gone", "a", "2026-12-21"));
    assert_eq!(old.problems_at(TODAY), none());
    // Days are counted right over a leap day and a new year.
    let left =
        |until: &str| with_entry(&entry("app", "test", "a", until)).quarantine[0].days_left(TODAY);
    assert_eq!(left("1970-01-01"), Some(-20_809));
    assert_eq!(left("2027-01-01"), Some(10));
    assert_eq!(left("2028-03-01"), Some(435));
}

#[test]
fn quarantine_names_one_repo_and_test() {
    for (repo, check, test, named) in [
        ("'*'", "test", "a", "repo"),
        ("'acme/*'", "test", "a", "repo"),
        ("app", "'*'", "a", "check"),
        ("app", "test", "*", "test"),
        ("app", "test", "auth*", "auth*"),
        ("app", "test", " ", "`test`"),
    ] {
        let bad = entry(repo, check, test, "2027-01-05");
        let problems =
            read(&[("org.yml", TEST), ("quarantine.yml", &bad)]).expect_err("one of each");
        assert_one(&problems, &["quarantine.yml", named]);
    }
    let got = app(&with_entry(&entry("app", "test", "a", "2027-01-05")), "");
    assert!(got.quarantined("test", "a", TODAY));
    assert!(!got.quarantined("test", "a b", TODAY));
    assert!(!got.quarantined("other", "a", TODAY));
}

#[test]
fn quarantine_for_unknown_check_is_a_problem() {
    let set = with_entry(&entry("app", "unit", "a", "2027-01-05"));
    assert_one(
        &set.problems_at(TODAY),
        &[
            "quarantine.yml",
            "`unit`",
            "acme/app",
            "`preci policy check`",
        ],
    );
    let own = "checks: {unit: {run: [npm, run, unit]}}";
    let files = |repo_file: &str| {
        policy(&[
            ("org.yml", TEST),
            (repo_file, own),
            ("quarantine.yml", &entry("app", "unit", "a", "2027-01-05")),
        ])
    };
    assert_eq!(files("repos/app.yml").problems_at(TODAY), none());
    assert_eq!(files("repos/api.yml").problems_at(TODAY).len(), 1);
}

#[test]
fn the_same_test_twice_is_a_problem_while_both_count() {
    let twice = |first: &str| {
        with_entry(&format!(
            "quarantine:\n- {{repo: app, check: test, test: a, until: {first}, reason: r}}\n- {{repo: acme/App, check: test, test: a, until: 2027-01-05, reason: r}}\n"
        ))
    };
    assert_one(&twice("2027-01-01").problems_at(TODAY), &["`a`", "twice"]);
    assert_eq!(twice("2026-12-01").problems_at(TODAY), none());
}

#[test]
fn quarantine_does_not_cross_repos() {
    let set = with_entry(&entry("App", "test", "a", "2027-01-05"));
    assert!(app(&set, "").quarantined("test", "a", TODAY));
    for other in ["acme/api", "other/app"] {
        let got = of(&set, other, "");
        assert!(!got.quarantined("test", "a", TODAY), "{other}");
        assert!(got.quarantine.is_empty());
    }
}

#[test]
fn only_the_quarantine_file_can_excuse_a_test() {
    let list = entry("app", "test", "a", "2027-01-05");
    for (file, head) in [("teams/a.yml", "repos: [app]\n"), ("repos/app.yml", "")] {
        let problems =
            read(&[("org.yml", TEST), (file, &format!("{head}{list}"))]).expect_err("wrong place");
        assert_one(
            &problems,
            &[
                file,
                "`quarantine`",
                "quarantine.yml",
                "`preci policy check`",
            ],
        );
    }
    for yaml in [
        list.as_str(),
        "checks: {test: {run: [npm, test], quarantine: [a]}}",
    ] {
        let said = parse_config(yaml).expect_err("a repo can't").to_string();
        assert!(said.contains("`quarantine`"), "{said}");
        assert!(said.contains("`preci quarantine add"), "{said}");
        assert!(!said.contains("preci doctor"), "{said}");
    }
    let open = "checks: {test: {run: [npm, test], overridable: [quarantine]}}";
    let problems = read(&[("org.yml", open)]).expect_err("not a field");
    assert_one(&problems, &["`quarantine`", "`overridable`"]);
}

// ---- conditions and the model proxy -------------------------------------------

#[test]
fn a_bad_condition_is_named_with_its_file() {
    let bad = "checks: {unit: {run: [npm, test], when: 'files.'}}";
    let set = policy(&[("org.yml", TEST), ("repos/app.yml", bad)]);
    let problems = set.bad_conditions(|when| (when == "files.").then(|| "does not parse".into()));
    assert_one(
        &problems,
        &[
            "repos/app.yml",
            "`unit`",
            "`when`",
            "does not parse",
            "`preci policy check`",
        ],
    );
    assert_eq!(set.bad_conditions(|_| None), none());
}

const PROXY: &str =
    "model_proxy: {required: true, prices: {small: {input: '3.00', output: '15.00'}}}\n";

#[test]
fn org_prices_win_over_repo_prices() {
    let set = policy(&[("org.yml", PROXY)]);
    let cheap = eval(
        "tool: cases, budget: {usd: '1.00'}, prices: {small: {input: '0.01', output: '0.01'}, own: {input: '1', output: '1'}}",
        "",
    );
    let got = app(&set, &cheap);
    let prices = &got.config.checks["answers"]
        .eval
        .as_ref()
        .expect("is set")
        .prices;
    assert_eq!(prices["small"].input, 3_000_000);
    assert_eq!(prices["own"].input, 1_000_000);
    assert_one(
        &got.notes,
        &[".preci.yml", "`small`", "`eval.prices`", "org.yml"],
    );
    let set = policy(&[("org.yml", PROXY), ("repos/app.yml", &cheap)]);
    assert_one(&set.problems(), &["repos/app.yml", "`small`", "org.yml"]);
}

#[test]
fn proxy_settings_only_in_org_file() {
    let got = app(&policy(&[("org.yml", PROXY)]), "");
    let proxy = got.model_proxy.clone().expect("applies to every repo");
    assert!(proxy.required);
    assert_eq!((proxy.cache_hours, proxy.tokens_per_day), (0, None));
    assert_ne!(got.hash(), app(&policy(&[("org.yml", "")]), "").hash());

    let problems = read(&[("org.yml", ""), ("repos/app.yml", PROXY)]).expect_err("wrong place");
    assert_one(
        &problems,
        &[
            "repos/app.yml",
            "`model_proxy`",
            "org.yml",
            "`preci policy check`",
        ],
    );
    for (body, named) in [
        ("usd_per_day: '5.00'", "`prices`"),
        ("tokens_per_day: 0", "0"),
        ("models: ['']", "`models`"),
    ] {
        let problems = read(&[("org.yml", &format!("model_proxy: {{{body}}}"))]).expect_err(body);
        assert_one(&problems, &["org.yml", "`model_proxy`", named]);
    }
}

#[test]
fn an_empty_quarantine_file_is_fine() {
    let files = BTreeMap::from([
        ("org.yml".to_string(), HEAD.to_string()),
        ("quarantine.yml".to_string(), "# nothing yet\n".to_string()),
    ]);
    let set = PolicySet::from_files(&files).expect("parses");
    assert!(set.quarantine.is_empty());
}

// ---- the same path on two hosts ----------------------------------------------

#[test]
fn rules_for_one_host_do_not_reach_another() {
    let org = "checks: {test: {run: [npm, test], overridable: [timeout]}}";
    let pci = |repo: &str| format!("repos: [{repo}]\nchecks: {{pci: {{run: [npm, run, pci]}}}}");
    let looser = "checks: {test: {run: [npm, test], timeout: 9h}}";
    let (on_github, on_gitlab) = ("github.com/acme/app", "gitlab.com/acme/app");
    for (listed, file, here, there) in [
        ("app", "repos/app.yml", on_github, on_gitlab),
        ("acme/app", "repos/App.yml", on_github, on_gitlab),
        (
            on_gitlab,
            "repos/gitlab.com/acme/app.yml",
            on_gitlab,
            on_github,
        ),
        (
            on_gitlab,
            "repos/GitLab.com/Acme/App.yml",
            on_gitlab,
            on_github,
        ),
    ] {
        let excused = entry(listed, "test", "a", "2027-01-05");
        let set = policy(&[
            ("org.yml", org),
            ("teams/pay.yml", &pci(listed)),
            (file, looser),
            ("quarantine.yml", &excused),
        ]);
        assert_eq!(set.problems_at(TODAY), none(), "{listed}");
        let got = of(&set, here, "");
        // What it requires, what it allows, and what it excuses.
        assert!(got.config.checks.contains_key("pci"), "{listed}");
        assert!(got.config.checks["test"].timeout.is_some(), "{listed}");
        assert!(got.quarantined("test", "a", TODAY), "{listed}");
        assert_eq!(got.notes, none(), "{listed}");

        let other = of(&set, there, "");
        assert!(!other.config.checks.contains_key("pci"), "{listed}");
        assert_eq!(other.config.checks["test"].timeout, None, "{listed}");
        assert!(!other.quarantined("test", "a", TODAY), "{listed}");
        assert_eq!(other.notes.len(), 3, "{:#?}", other.notes);
        for note in &other.notes {
            assert!(note.contains(here) && note.contains(there), "{note}");
            assert!(note.ends_with("`preci propose`."), "{note}");
        }
        assert_eq!(of(&set, "gitlab.com/acme/web", "").notes, none());

        let names = set.names();
        assert_eq!(names.len(), 3, "{names:#?}");
        assert!(
            names.values().all(|repos| repos.iter().eq([here])),
            "{names:#?}"
        );
    }
}

#[test]
fn a_file_for_each_host_applies_to_its_own() {
    let own = |timeout: &str| format!("checks: {{t: {{run: [npm, test], timeout: {timeout}}}}}");
    let set = policy(&[
        ("org.yml", ""),
        ("repos/app.yml", &own("1m")),
        ("repos/gitlab.com/acme/app.yml", &own("2m")),
        // The owner there need not be the org.
        ("repos/gitlab.com/acme-inc/app.yml", &own("3m")),
        // GitLab has groups in groups.
        ("repos/gitlab.com/acme/platform/app.yml", &own("4m")),
    ]);
    for (owner, minutes) in [
        ("github.com/acme", 1),
        ("gitlab.com/acme", 2),
        ("gitlab.com/acme-inc", 3),
        ("gitlab.com/acme/platform", 4),
    ] {
        let got = of(&set, &format!("{owner}/app"), "");
        let timeout = got.config.checks["t"].timeout.expect("is set");
        assert_eq!(timeout.as_secs(), minutes * 60);
        assert_eq!(got.notes, none());
    }
}

#[test]
fn a_host_that_no_repo_can_have_is_an_error() {
    for file in [
        "repos/github.com/acme/app.yml",
        "repos/gitlab/acme/app.yml",
        "repos/gitlab.com/app.yml",
        "teams/gitlab.com/pay.yml",
    ] {
        let problems = read(&[("org.yml", ""), (file, "")]).expect_err(file);
        assert_one(
            &problems,
            &[
                file,
                "repos/<host>/<owner>/<name>.yml",
                "`preci policy check`",
            ],
        );
    }
    let problems =
        read(&[("org.yml", ""), ("teams/a.yml", "repos: [work/acme/app]")]).expect_err("an alias");
    assert_one(&problems, &["teams/a.yml", "work/acme/app"]);
}

#[test]
fn a_repo_on_github_com_is_written_without_its_host() {
    let short = |name: &str| RepoName::parse(name).unwrap().short().to_string();
    assert_eq!(short("acme/app"), "acme/app");
    assert_eq!(short("github.com/acme/app"), "acme/app");
    assert_eq!(short("gitlab.com/acme/a/b"), "gitlab.com/acme/a/b");
}
