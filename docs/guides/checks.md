<!-- fixture: node-vitest -->

# Choose your checks

You decide what has to pass before a push. It is one file, `.preci.yml`, at the root of your repo. preci
writes the first version for you.

## Let preci write it

<!-- run contains="Saved .preci.yml" -->
```sh
preci init --yes
```

It looks for checks in your CI script, your workflows, your package scripts and your test folder, in that
order. `preci init` without `--yes` shows them and asks first.

Then commit the file. **It counts for everyone once it is on your default branch.**

## Start from nothing

If preci finds nothing, write the command that you would type:

```yaml
version: 1
checks:
  test:
    run: [make, test]
    kind: test
mode: block
guard: warn
```

`preci doctor` reads the file and names a mistake with its line. `preci run` tries it.

## Add a check

```yaml
checks:
  lint:
    run: [npm, run, lint]
    kind: lint
  test:
    run: [npm, test]
    kind: test
    timeout: 10m
```

- `run` is a list, one word each. For pipes and `&&`, write a text and add `shell: true`:

  ```yaml
  checks:
    schema:
      run: "node build-schema.js | diff schema.json -"
      shell: true
  ```

- `kind` says what it is: `test`, `lint`, `typecheck`, `build`, `eval` or `other`. preci runs failed tests
  again only for `test`.
- `timeout` stops a check that hangs. Without one it is 30 minutes.

A stop, by the time limit, for memory, with Ctrl+C or because nobody waits for the run any more, ends all that
the check started, also a build daemon that the check started itself. One that was there before is not
touched. On Linux and macOS a stop also leaves your own browser, editor or app that a check opened, and it can
miss a process that left the check and hides where it came from, as redis does when it runs in the background.
The check's log names what was ended outside of the check's process group.

## Run only when it matters

```yaml
checks:
  web:
    run: [npm, test]
    cwd: web
    paths: ["web/**", "package-lock.json"]
```

The check runs when your change touches one of these files. More in [Monorepo](monorepo.md).

## One after the other

Checks run at the same time. When one needs another one first, say so:

```yaml
checks:
  build:
    run: [npm, run, build]
  e2e:
    run: [npm, run, e2e]
    depends_on: [build]
```

If `build` fails, `e2e` is skipped, because its result would mean nothing.

## Leave a check to hosted CI

```yaml
checks:
  integration:
    run: [make, integration]
    where: remote
```

preci lists it and doesn't run it here.

## Let a check fail without stopping the push

```yaml
checks:
  links:
    run: [npm, run, check-links]
    required: false
```

The report shows the failure, and the push goes ahead.

## Turn a check off

```yaml
disabled:
  - check: e2e
    reason: "The test account is locked"
```

Every run lists it as off, with the reason, so that nobody forgets it. It never counts as passed.

## Change the checks of a repo that others use

1. Edit `.preci.yml` and try it with `preci run`, which uses your copy.
2. Send only this change as a pull request:

   ```sh
   preci propose
   ```

3. Once it is merged, it counts for everyone.

Until then a push is checked with the file on the default branch. So nobody, and no agent, can make a push green
by editing the checks in the same push. See [Changes to the checks](../concepts.md#changes-to-the-checks).

## Next

- Every key: [`.preci.yml` reference](../reference/config.md)
- The same checks in many repos: [Set up a team](../getting-started/team.md#2-share-checks-between-repos)
