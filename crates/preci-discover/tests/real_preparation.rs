//! `echo` and plain installs check nothing. They are only there for a check that follows.

mod common;

use common::{CI, held, here, job};

#[test]
fn a_job_that_only_prepares_or_prints_has_no_check() {
    for steps in [
        &["run: cargo fetch"][..],
        &["run: 'echo \"all good\"'"],
        &["{ name: Tests passed, run: 'echo done' }"],
        &["run: pnpm install --frozen-lockfile", "run: echo ok"],
        &["run: cargo fetch", "run: npm publish"],
    ] {
        let ci = job("", steps);
        assert_eq!(here(&[(CI, &ci)]), [""; 0], "{steps:?}");
        assert!(
            held(&[(CI, &ci)])
                .iter()
                .all(|h| !h.contains("cargo-fetch"))
        );
    }
}

#[test]
fn an_install_before_a_check_stays() {
    let ci = job(
        "",
        &[
            "run: cargo fetch",
            "run: cargo test",
            "run: 'echo \"done\"'",
        ],
    );
    assert_eq!(
        here(&[(CI, &ci)]),
        ["j/cargo-fetch: cargo fetch", "j/cargo-test: cargo test"]
    );
}

#[test]
fn the_same_command_again_after_a_hosted_step_runs_once() {
    let hosted = "run: ./scripts/publish.sh";
    let ci = job("", &["run: cargo check", hosted, "run: cargo check"]);
    assert_eq!(here(&[(CI, &ci)]).len(), 1);
    let ci = job(
        "",
        &["run: cargo test", "run: cargo build", "run: cargo test"],
    );
    assert_eq!(here(&[(CI, &ci)]).len(), 3);
}

/// It would fail before each push, or pass and say nothing.
#[test]
fn a_look_at_what_only_hosted_ci_made_stays_there() {
    let fetch = "uses: actions/download-artifact@v4";
    for looks in [
        "run: test -f dist/index.html",
        "run: 'for i in 1 2; do test -s reports/$i.json; done'",
        "run: '[ -z \"$(git status --porcelain)\" ] || exit 1'",
        "run: npx vitest run --merge-reports",
        "run: npx playwright merge-reports",
    ] {
        let ci = job("", &[fetch, looks]);
        assert_eq!(here(&[(CI, &ci)]), [""; 0], "{looks}");
    }
    let ci = job("", &["run: 'test \"$(uname -m)\" = x86_64'"]);
    assert_eq!(here(&[(CI, &ci)]), [""; 0]);
    // It looks at the source, but `test` is none of the tools that run unasked.
    let ci = job("", &["run: test ! -d vendor", fetch, "run: cargo test"]);
    assert_eq!(here(&[(CI, &ci)]), ["j/cargo-test: cargo test"]);
}

#[test]
fn a_part_of_the_tests_or_a_warm_cache_is_no_check() {
    let ci = job(
        "",
        &[
            "{ run: make test-integration, env: { TEST_SHARD: 1, TEST_TOTAL_SHARDS: 3 } }",
            "{ name: Warm the compile cache, run: make test-compile }",
            "{ if: \"!contains(github.event.pull_request.labels.*.name, 'ok')\", run: 'echo \"Add the label\"; exit 1' }",
            "run: 'cargo test --test system -- --ignored'",
        ],
    );
    assert_eq!(here(&[(CI, &ci)]), [""; 0]);
}
