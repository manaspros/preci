<!-- fixture: python-pytest -->

# Slow checks

You wait only for what your change needs. preci already runs checks side by side and doesn't repeat what has
passed. This page is about the rest.

## Know what is already done for you

- Checks that don't depend on each other run at the same time, as far as memory allows.
- A check that passed doesn't run again until something it watches changes. It shows as `cached`.
  [When a pass is reused](../concepts.md#when-a-pass-is-reused)
- Two pushes of the same commit share one result.

## Find the slow one

<!-- run -->
```sh
preci run
preci digest --json
```

In the JSON, `duration_ms` is the time of each check. If a check waited for its turn, that is a matter of
[memory](memory.md).

## Make it shorter

Try these in this order:

1. **Run it for fewer changes.** Give the check [`paths`](monorepo.md). A change in the docs then doesn't start
   the tests.
2. **Split it.** Two checks with their own `paths` run side by side and are reused one by one. Put the quick
   ones, such as lint and types, in checks of their own.
3. **Leave the slowest to hosted CI** with `where: remote`. The push stays quick, and the full suite still runs
   there, where it counts as hosted minutes.
4. **Don't let it stop the push.** With `mode: async` for the whole repo, the checks start in the background and
   the push goes ahead at once. You hear about a failure afterwards.

```yaml
checks:
  unit:
    run: [npm, run, test:unit]
    kind: test
    paths: ["src/**", "test/**", "package-lock.json"]
  e2e:
    run: [npm, run, e2e]
    where: remote
```

## Heavy checks

preci knows how long each check took here. A check is heavy when it took 2 minutes or more three times in a row
(not counting the first run), or lacked memory. If a hosted workflow runs it too, the next result that preci shows ends
with one line that offers to leave it there. There it uses hosted minutes again, so preci only offers it.

preci says that a workflow runs a check only where that is sure. Every push, or every pull request into the default
branch, has to start it, with no `paths` or `types` filter. No job or step on the way may have `if:` or
`continue-on-error`, and the command has to be on a line of its own (`cd`, `||` and the like make it unsure). With
`replaces`, every claimed step has to be there still. preci reads only the files of the repo: it can't see that a
workflow is turned off on GitHub, that Actions is off for the repo or its billing, or that you work in a fork. Look at
the runs on GitHub before you leave a check to them.


```text
preci: `e2e` usually takes 6 min here and a workflow of this repo runs it too. To leave it to hosted CI, where it counts as hosted minutes: `preci ci-only e2e`. To keep it here and not be asked again: `preci ci-only e2e --keep`.
```

It is said once, and again only when the check takes double the longest time or half the shortest time that it was
said for. Under a failed result there is no offer unless the
check ran out of memory or time, and an agent doesn't get it when its digest is full. Nothing changes without you: a check that is left to
hosted CI no longer runs before a push, so an agent is told to ask you. A green push stays silent.

Before the first run, `preci init` names the checks that will likely be heavy, such as tests in a browser, a Docker
build or a release build of a Rust workspace. At a terminal you can tick those to leave to hosted CI, where they
count as hosted minutes. None is ticked at the start.

This offer is not for everyone: [Who preci is not for](../faq.md#who-is-preci-not-for).

## Keep your computer usable

Checks run with a lower priority than your other programs. If that is not enough, give them fewer cores:

<!-- run contains="half" -->
```sh
preci cores half
```

The setting is yours, for this computer, and never in the repo. `preci cores all` takes it back, and a number such as
`preci cores 4` works too. preci asks the tools of all running checks for at most that many workers together (`preci
explain memory` lists how). A check that finds too few cores free waits for its turn, also behind a check of another
repo, and never gets fewer than two where the limit has two. One check always runs, and two commands in one pipeline
don't wait for each other. A command after `preci --` that may be a server counts with at most half of the limit. A number of jobs that you or the repo set still wins.

The number is read when a preci starts its first check: a run that is already going, an agent's MCP server and a
build host keep the old one until they start again, and a build host goes by what was set on that host. Only the tools
in `preci explain memory` are told. Webpack, Playwright, Gradle, Maven, `make`, and Jest behind a script such as
`npm test` start as many workers as they like.

Fewer cores mean a slower check. A first `cargo build -p preci-cli` took 52 seconds with 4 jobs and 60 seconds with
2, on a GitHub Linux runner with 4 cores (one run of each). A build with many crates side by side loses more than one
that waits for a few big ones.

## Rust

preci runs your check in your folder, with your `target` folder and your flags, so cargo rebuilds what it would
rebuild without preci. Measured on this repo (21 crates) with `cargo build -v`, after a one line change, the same
with and without preci:

| Change in | `cargo clippy --workspace --all-targets` checks again | `cargo test -p preci-flaky --no-run` builds again |
|---|---|---|
| nothing | no crate, 0.3 s | no crate, 0.1 s |
| a crate that few use (`preci-flaky`) | 3 crates, 8 s | 1 crate, 0.4 s |
| the crate that all use (`preci-core`) | 20 crates, 18 s | 2 crates, 3 s |

The times are from one run on a GitHub Linux runner with 4 cores. The first `clippy` there took 48 seconds.

What makes a second run slow is mostly the repo, so this is what helps:

- A change in a crate that many use rebuilds all of them. Keep the crate that everyone uses small and calm.
- Give the checks of one crate their own [`paths`](monorepo.md), so that other changes don't start them.
- Test what the change can break (`cargo test -p <crate>`) before a push, and leave the whole workspace to hosted CI.
- A `CARGO_TARGET_DIR` of its own, such as for a second toolchain, builds everything twice the first time.
- `clippy` and `cargo test` don't share what they build, so the first run of each pays in full.
- A run that signs a result (`preci verify`) builds in a clean copy of the commit, not in your `target` folder. The
  first one is a full build.

## Know the limits

| What | Limit |
|---|---|
| One check | 30 minutes, or its `timeout` |
| All checks of one push, in a hook | 25 minutes. A check that failed by then stops the push, and so does an unfinished one that shared rules require. Otherwise it goes ahead, and preci names what was **not checked** |
| Waiting for memory behind other runs | 10 minutes |

So a suite of more than 25 minutes can't guard a push. Run it with `preci run` before you push: its passes count for
the push, if the files are the same. Or leave it to hosted CI with `preci ci-only <check>`.

## Next

- Your agent stops waiting before the checks are done: [When an agent is cut off](long-runs.md)
- Tests that sometimes fail: [Flaky tests](flaky-tests.md)
