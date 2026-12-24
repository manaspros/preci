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
   there.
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
