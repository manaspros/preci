<!-- fixture: python-pytest -->

# Pay less for hosted CI

There are two ways to pay for nothing: a push that was going to fail, and a push that has already passed on
your laptop. preci stops the first by itself. The second takes one change in your workflow.

On public repos GitHub's standard runners are free. There you save waiting time, not money.

<picture>
  <source media="(max-width: 600px) and (prefers-color-scheme: dark)" srcset="../assets/how-phone-dark.svg">
  <source media="(max-width: 600px)" srcset="../assets/how-phone-light.svg">
  <source media="(prefers-color-scheme: dark)" srcset="../assets/how-dark.svg">
  <img src="../assets/how-light.svg" width="100%" alt="The same broken push, twice. Without preci: 16 hosted jobs start, 15 fail, 17 billed minutes, $0.41, and the agent pushes again. With preci: the push is stopped on the laptop after about 8 seconds, the agent gets a few lines that say what to fix, 0 hosted jobs start, $0.">
</picture>

A real commit from building preci, at GitHub's list price: one line in `Cargo.toml` twice.

## Stop failing pushes

Turn on the git hook in each repo, or the part for your coding agent:

<!-- run contains="the pre-push hook is installed" -->
```sh
preci add git-hook
```

A push that fails here never reaches GitHub, so no hosted job starts. You need nothing else for this.

## Run each commit once

Does your workflow start on every `push` and on `pull_request`? Then GitHub runs it twice for each commit of a pull request
from your own repo. This has nothing to do with preci, and is quickly repaired:

```yaml
on:
  push:
    branches: [main]
  pull_request:
```

Pushes to a branch without a pull request then start nothing, and neither do tags. If the workflow also releases on a
tag, add `tags:` with your pattern under `push`. GitHub starts no `pull_request` run while the pull request has a merge
conflict. Take the name of your own main branch. `preci hosted` offers this change, too.

## Stop paying twice

`preci setup` asks where CI should run. With the second answer, GitHub skips a job when the checks
that do the same passed on your computer. This command shows it for each job of the repo, and does it
after a yes:

```sh
preci hosted
```

It says which jobs GitHub can skip and which keep running, each with the reason. Then it shows the
exact change of the workflow files: a condition for each job that can be skipped, and nothing for a
job that releases, deploys, publishes or that preci doesn't fully understand. In a file that only
checks it also cancels runs that a newer push replaced, and starts one run for a commit instead of
two. Comments and formatting stay. `preci propose` opens a pull request with the change, and it
counts for everyone once that is merged. `preci hosted --undo` takes it back.

### When a job is covered

A job is covered when each of its steps that checks something runs here, too: the same command, in
the same folder, with the same settings. If one step isn't, the job keeps running and preci names
the step. For a job on another system than yours preci asks, because a failure that only that system
has would then be found late. A yes is written into `.preci.yml`:

```yaml
checks:
  test:
    run: [npm, test]
    replaces: ["ci.yml/test: npm test"]
```

### What happens at a push

From then on the git hook, or the hook of your agent, tells GitHub before each push which jobs passed
here. It sets a variable of the repo with the id of the commit, through your `gh` login. Your commits
are not changed.

### When GitHub runs everything

- for your default branch, for tags, and for pull requests to another branch than the default one
- when you start a run again by hand
- when files were not committed while the checks ran, or the checks didn't finish
- when the push changes `.preci.yml` or the workflow
- when the commit was on GitHub before
- when your branch doesn't have the newest commit of the default branch
- when there is no `gh`, no login, no write access or no answer within 5 seconds. The push goes
  ahead, and one line says why

GitHub starts no runner for a skipped job and counts it as passed, also where it is required.
`preci status` and `preci doctor` show whether it works.

Anyone who can write to the repo can set such a variable by hand. Use this only where that is
acceptable, and keep CI on your default branch for releases and deploys. For results that nobody can
make up, an org can run a [server](../getting-started/org-self-host.md). It is optional, and nothing above needs it.

### Tell reviewers, too

To tell reviewers that the checks passed, `preci add signoff` posts a commit status `preci` after the
push. It is only information and skips nothing.

## See what you saved

<!-- run contains="on" -->
```sh
preci add stats
preci stats
```

It counts from the moment you turn it on, for the repo you are in. The numbers stay on this computer, and
`preci remove stats` deletes them.

- **Counted:** pushes that a hook held back, and how many different commits; checks that ran; checks that were
  taken from the cache; flaky tests.
- **Estimated:** hosted minutes not spent. That is the number of commits held back, times the usual length of
  your CI jobs. It assumes that each of these commits would have started the jobs once. Jobs that GitHub skipped are not in it.

preci shows no minutes before it knows how long a job takes. With the part `ci` it reads your recent
successful runs with `gh`. Or tell it:

```sh
preci stats --job "test=8m"
preci stats --price 0.006      # what your runner costs per minute
preci stats --since 30d
```

It shows money only when you give the price and the repo is not public. Take the price from your own plan.

## When this doesn't help

- A **passing** push still starts your workflows, unless you use `preci hosted`.
- Release and deploy jobs stay hosted.
- `git push --no-verify` skips the git hook.

## Next

- Everyone in the team: [Set up a team](../getting-started/team.md)
- Which steps can run on a laptop at all: [Use it with GitHub Actions](github-actions.md)
- For marks that nobody can write by hand: [Run your own server](../getting-started/org-self-host.md)
