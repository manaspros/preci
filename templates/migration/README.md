# Move hosted CI to on-demand

A hosted workflow with a `pull_request` trigger runs on every push to a pull request, before preci
has a result. To save those runs, let the preci server start the workflow only when it needs to:

- no verified result arrived in time,
- a spot check picked the pull request,
- a job or matrix leg that no local check covers.

[`before.yml`](before.yml) and [`after.yml`](after.yml) show the same workflow before and after.

## What to change

1. Remove `pull_request` from `on:`.
2. Keep `push` to your default branch, so CI still runs after a merge. It works when the preci
   server is down.
3. Add `workflow_dispatch` with a string input named `preci_legs`. The server sends JSON such as
   `{"test":["windows-latest"]}`: job ids, each with the matrix values to run.
4. Run a job only when the input asks for it: `if: ${{ !inputs.preci_legs || fromJSON(inputs.preci_legs).test }}`.
   A skipped job reports success, so the job runs on a push, where there is no input.
5. Take the matrix from the input, with your full matrix as the default:
   `${{ fromJSON(inputs.preci_legs || '{"test":["ubuntu-latest","windows-latest"]}').test }}`.

The workflow file must exist on the default branch before GitHub lets anyone dispatch it.

## List the jobs

The server doesn't read workflow files to work out your jobs. You list them in `.preci.yml`:

```yaml
hosted:
  - { id: ci.yml/test, leg: ubuntu-latest, name: test (ubuntu-latest), os: linux }
  - { id: ci.yml/test, leg: windows-latest, name: test (windows-latest), os: windows }
checks:
  test:
    run: npm test
    shell: true
    replaces: ["ci.yml/test"]
```

`name` is the job name GitHub shows. Check the list against the files, or print a matching one:

```sh
preci policy workflows
preci policy workflows --fix-list
```

The command reads the files in your working copy and the `hosted` list in `.preci.yml`. It does not
see `hosted` entries that only your org policy has. It works out the names from `name:`, the job id
and a matrix with one key. For other matrices, and for jobs that call another workflow, check the
names yourself.

`setup` commands, such as `npm ci`, go in `setup:`, because `preci verify` runs on a clean copy.
`uses:` steps are never imitated: a job that needs them is covered only if you write `replaces` on a
check yourself.

## If the workflow differs on a branch

Dispatch runs the pull request branch's copy of the workflow. When that copy differs from the
default branch's, a CODEOWNER has to approve before its result counts.
