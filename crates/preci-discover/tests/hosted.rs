//! Which workflows GitHub may do without.

use preci_discover::hosted::read;

fn keep(file: &str, text: &str) -> Option<String> {
    static REPO: std::sync::OnceLock<preci_testkit::FixtureRepo> = std::sync::OnceLock::new();
    let fx = REPO.get_or_init(|| {
        let fx = preci_testkit::fixture("empty");
        fx.write(
            "package.json",
            r#"{"scripts":{"test":"vitest","ship":"npm publish","lint":"npm publish"}}"#,
        );
        fx
    });
    read(fx.dir.path(), file, text).unwrap().keep
}

fn job(steps: &str) -> String {
    format!("on: [push, pull_request]\njobs:\n  test:\n    steps:\n{steps}")
}

#[test]
fn a_workflow_of_checks_and_their_preparation_only_checks() {
    let text = job(
        "      - uses: actions/checkout@v4\n      - uses: actions/setup-node@v4\n      - run: npm ci\n      - run: npm test\n      - run: cargo test --target ${{ matrix.target }}\n        env:\n          TOKEN: ${{ secrets.TOKEN }}\n",
    );
    assert_eq!(keep("ci.yml", &text), None);
}

#[test]
fn whatever_does_more_or_is_not_understood_is_kept_with_the_reason() {
    let steps = [
        ("      - run: npm ci && npm publish\n", "npm publish"),
        (
            "      - run: npm test\n      - run: npm publish\n",
            "publish",
        ),
        ("      - run: ./run.sh\n", "run.sh"),
        ("      - run: npm run ship\n", "ship"),
        ("      - run: npm run lint\n", "publish"),
        ("      - run: npm run ${{ matrix.task }}\n", "zzz"),
        (
            "      - run: npm test ${{ secrets.A }}\n",
            "only GitHub has",
        ),
        (
            "      - run: npm test\n      - uses: acme/notify@v1\n        if: failure()\n",
            "acme/notify",
        ),
        (
            "      - run: npm test\n        shell: pwsh\n",
            "another shell",
        ),
        ("      - run: npm test\n      - run: git push\n", "git push"),
        ("      - uses: actions/checkout@v4\n", "no check"),
    ];
    for (steps, word) in steps {
        let why = keep("ci.yml", &job(steps)).unwrap_or_else(|| panic!("{steps}"));
        assert!(why.contains(word), "{steps}: {why}");
    }
    let test = "jobs:\n  test:\n    steps:\n      - run: npm test\n";
    let heads = [
        (
            "on:\n  push:\n  schedule:\n    - cron: '0 0 * * *'\n",
            "schedule",
        ),
        (
            "on:\n  push:\n    branches: [main]\n    tags: ['v*']\n",
            "tags",
        ),
        ("on: [push, merge_group]\n", "merge_group"),
        ("on: workflow_dispatch\n", "no push"),
        (
            "on: push\npermissions:\n  contents: write\n",
            "write to GitHub",
        ),
        ("name: Release\non: push\n", "name says"),
    ];
    for (head, word) in heads {
        let why = keep("ci.yml", &format!("{head}{test}")).unwrap_or_else(|| panic!("{head}"));
        assert!(why.contains(word), "{head}: {why}");
    }
    assert!(keep("deploy.yml", &format!("on: push\n{test}")).is_some());
    let jobs = [
        (
            "  a:\n    environment: prod\n    steps:\n      - run: npm test\n",
            "environment",
        ),
        (
            "  deploy-docs:\n    steps:\n      - run: npm test\n",
            "deploys",
        ),
        (
            "  a:\n    uses: ./.github/workflows/b.yml\n",
            "another workflow",
        ),
    ];
    for (jobs, word) in jobs {
        let why = keep("ci.yml", &format!("on: push\njobs:\n{jobs}")).unwrap();
        assert!(why.contains(word), "{jobs}: {why}");
    }
}

#[test]
fn a_file_says_which_checks_it_reports_and_what_it_waits_for() {
    let text = "name: CI\non: push\njobs:\n  lint:\n    steps: []\n  test:\n    strategy:\n      matrix:\n        os: [a, b]\n    steps: []\n  other:\n    name: check ${{ matrix.x }}\n    steps: []\n";
    let read_it = |text| read(std::path::Path::new("."), "ci.yml", text).unwrap();
    let ci = read_it(text);
    assert_eq!(ci.name, "CI");
    let reports = |context: &str| ci.checks.iter().any(|c| c.may_be(context));
    for yes in ["lint", "test", "test (a)", "check 3"] {
        assert!(reports(yes), "{yes}");
    }
    for no in ["lint (a)", "tests", "codecov/patch"] {
        assert!(!reports(no), "{no}");
    }
    let deploy = read_it("on:\n  workflow_run:\n    workflows: [CI]\njobs: {}\n");
    assert_eq!(deploy.after, ["CI"]);
    assert!(read(std::path::Path::new("."), "x.yml", "a: [").is_err());
}
