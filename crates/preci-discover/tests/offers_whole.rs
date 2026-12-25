//! An offer says that preci shows all of it only when that is so. Otherwise nothing is ticked.

mod common;

use common::{CI, found, job, package};
use preci_discover::{Offer, offers};

const HID: &str = "wipe-everything --all";

fn offer(files: &[(&str, &str)]) -> Offer {
    let mut all = offers(&found(files));
    assert_eq!(all.len(), 1, "{files:?}: {all:#?}");
    all.remove(0)
}

fn is_cut(name: &str, files: &[(&str, &str)]) {
    let offer = offer(files);
    assert!(!offer.whole && !offer.sensible, "{name}: {offer:#?}");
}

/// preci doesn't read what these start, and some of them can't be read at all.
#[test]
fn a_runner_that_is_not_read_to_its_end() {
    for run in [
        "pdm run test",
        "hatch run test",
        "pipenv run test",
        "poetry run test",
        "uv run tests",
        "bundle exec rake test",
        "nox -s test",
        "tox -e test",
        "npx gulp test",
        "npx grunt test",
        "nx run-many -t test",
        "turbo run test",
        "mise run test",
        "just test",
        "task test",
        "pre-commit run --all-files",
        "lefthook run test",
        "python -m scripts.tests",
        "make -C sub test",
        "npm ci && acme-lint",
    ] {
        is_cut(run, &[(CI, &job("", &[&format!("run: {run}")]))]);
        let script = package(&[("test", &format!("{run} && jest"))]);
        is_cut(run, &[("package.json", &script)]);
    }
}

#[test]
fn an_install_runs_the_scripts_of_the_repo() {
    let text = package(&[("test", "npm ci && jest"), ("postinstall", HID)]);
    is_cut("postinstall", &[("package.json", &text)]);
}

#[test]
fn a_makefile_with_more_than_one_plain_recipe() {
    for text in [
        "CMD = wipe\ntest:\n\t$(CMD)\n\tgo test ./...\n",
        "test: a\n\tgo test ./...\ntest: b\na:\n\ttrue\nb:\n\twipe\n",
        "test: a.stamp\n\tgo test ./...\n%.stamp:\n\twipe\n",
        "include other.mk\ntest:\n\tgo test ./...\n",
        "test:\n\t$(MAKE) -C sub\n",
    ] {
        is_cut(text, &[("Makefile", text)]);
    }
    let plain = "test: lint\n\tgo test ./...\nlint:\n\tgo vet ./...\n";
    let plain = offers(&found(&[("Makefile", plain)]));
    assert_eq!(plain.len(), 2);
    assert!(plain.iter().all(|o| o.whole && o.sensible), "{plain:#?}");
}

#[test]
fn a_file_that_names_another_one() {
    let sources = [
        (
            "package.json",
            &*package(&[("test", "bash scripts/t.sh && jest")]),
        ),
        ("scripts/t.sh", ". scripts/o.sh\ngo test\n"),
        ("scripts/o.sh", HID),
    ];
    is_cut("source", &sources);
    let no_ending = package(&[("test", "bun scripts/test")]);
    is_cut(
        "no ending",
        &[("package.json", &no_ending), ("scripts/test.ts", HID)],
    );
}

/// All of it is on the screen, so one yes is enough. What a test loads is the business of the tests.
#[test]
fn what_is_shown_to_its_end_is_ticked() {
    let sh = [
        (
            "package.json",
            &*package(&[("test", "bash scripts/t.sh && jest")]),
        ),
        (
            "scripts/t.sh",
            "set -e\nif [ -n \"$CI\" ]; then\n  go vet ./...\nfi\ngo test ./...\n",
        ),
    ];
    let node = [
        ("package.json", &*package(&[("test", "node test/run.js")])),
        ("test/run.js", "require('./other')\n"),
    ];
    let cross = package(&[("test", "cross-env CI=1 jest")]);
    let nested = package(&[
        ("test", "npm run lint && cross-env CI=1 jest"),
        ("lint", "eslint ."),
    ]);
    for files in [&sh[..], &node, &[("package.json", &*cross)]] {
        let offer = offer(files);
        assert!(offer.whole && offer.sensible, "{offer:#?}");
    }
    // The tool stands there, only not which version of it.
    for run in [
        "uv run ruff check",
        "npx eslint .",
        "pnpm exec eslint .",
        "set -eo pipefail && ruff check",
    ] {
        let offer = offer(&[(CI, &job("", &[&format!("run: {run}")]))]);
        assert!(offer.whole && offer.sensible, "{offer:#?}");
    }
    // Without TypeScript in the repo it is another package.
    let tsc = [(CI, &*job("", &["run: npx tsc --noEmit"]))];
    is_cut("npx tsc", &tsc);
    let nested = offers(&found(&[("package.json", &nested)]));
    assert!(nested.iter().all(|o| o.whole), "{nested:#?}");
}

/// One of them is the reason, and the others are on the screen as well.
#[test]
fn each_unknown_value_of_a_step_is_shown() {
    let step = "{ run: npm test, env: { AAA: '1', CI: 'true', ZED: wipe } }";
    let ci = job("", &[step]);
    let files = [(CI, &*ci), ("package.json", &package(&[("test", "jest")]))];
    let offer = offer(&files);
    let all = format!("{} {}", offer.line, offer.script.join(" "));
    assert!(
        all.contains("AAA: 1") && all.contains("ZED: wipe"),
        "{offer:#?}"
    );
    assert!(!all.contains("CI: true"), "{offer:#?}");
}

/// The number stands for the values of the step, too.
#[test]
fn another_value_is_another_text() {
    let mark = |value: &str| {
        let step = format!("{{ run: npm test, env: {{ AAA: '1', ZED: {value} }} }}");
        let ci = job("", &[&step]);
        offer(&[
            (CI, &ci),
            ("package.json", &package(&[("test", "acme-test")])),
        ])
        .mark
    };
    assert_ne!(mark("one"), mark("two"));
    assert_eq!(mark("one"), mark("one"));
}
