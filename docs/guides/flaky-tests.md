<!-- fixture: python-pytest -->

# Flaky tests

A flaky test passes and fails on the same code. preci tries failed tests again and labels them `FLAKY`, so
neither you nor your agent repairs code that is fine. This is on from the start.

## What happens to the push

When a check of `kind: test` fails, preci runs the failed tests once more. If they all pass, the whole check runs
again, and **that** run decides:

| The whole check, second time | The check |
|---|---|
| passes | passes. The report shows the test as `FLAKY` |
| fails | fails, and the push is stopped |

`FLAKY` can also come from the history: the test has passed and failed on the same files before. The label alone
is no pass. If the test fails now, and again when it is tried once more, the push is stopped.

## Look at the history of a test

The report of a failed run names the test:

<!-- apply: break -->
<!-- run exit=1 contains="tests/test_text.py::test_slugify" -->
```sh
preci run
```

Take the name from there:

<!-- run contains="test_slugify" -->
```sh
preci history "tests/test_text.py::test_slugify"
```

It lists the runs in which the test failed, and how each was labelled. preci keeps the last 50 runs of a repo.

## Try more than once

```yaml
checks:
  test:
    run: [pytest]
    kind: test
    rerun_failed: 2
```

One pass in the two tries is enough for a test. The whole check then has to pass, too. The default is 1 for tests and 0 for everything else. `rerun_failed: 0` turns it off for a check.

## What it needs

preci has to know which tests failed. It reads the output of Vitest, Jest, Mocha, `node --test`, pytest, unittest,
`go test` and `cargo test`, and the report of any tool that writes JUnit. When it finds no test names in the log, it
doesn't try again, and the failure counts.

It runs only the failed tests again when the check calls one of these tools directly, such as `run: [pytest]`, or
through a package.json script that is a single command, such as `npm test` with `"test": "vitest run"`.

The whole check runs again instead:

- behind `make`, or with several commands in one check or script,
- with `shell: true`,
- when the second try didn't run one of the failed tests,
- when a test name or a path has characters that a shell could take for a command, and a shell reads the command:
  `npx`, `npm`, `pnpm`, `yarn`, `bun` or a `.cmd` file. For Vitest, Jest, Mocha and `node --test`, one failed name is
  still picked by its words. With Vitest and Jest and several names, only their files run.

A check that passes on the second try passes, and preci says that it did. Nothing of it is labelled `NEW`.

A test counts as passed only when the output or the report of that run names it. A tool that prints a dot for a
test that passes doesn't do that. Then there is no `FLAKY`, but a check whose own command passes in the second try
still passes. Where the check names a report, that try must write it anew: an old report makes it prove nothing.

A test that has failed in three runs on the same files, and never passed, isn't tried again.

## Failures that are older than your change

`BASE-FAILING` is something else: the test also fails on your default branch. To find that out, preci runs up to
five failed tests on a clean copy of the base, for at most two minutes. With more failures, or if that copy can't run
them, there is no label. [The labels](../concepts.md#the-digest)

## Excuse one test for a while

A repo can't excuse its own tests. A repo with [shared checks](../getting-started/team.md#2-share-checks-between-repos)
can: a reviewed change there lets one test fail for at most 30 days, with a reason. Run this in a clone of the
central repo:

```sh
preci quarantine add "tests/test_pay.py::test_refund" --check test --repo acme/web --days 14 --reason "Race in the payment stub"
preci propose
```

The check then passes if that test is the only failure, and if a second run without it passes. This needs a check
that calls the test tool directly.

## Forget the history

`preci remove flaky` turns the labels from history off and deletes the history of this repo.

## Next

- Slow as well as flaky? [Slow checks](slow-tests.md)
- It fails only in hosted CI: [Read a hosted failure](github-actions.md#read-a-hosted-failure)
