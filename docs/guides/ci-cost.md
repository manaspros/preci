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
conflict. Take the name of your own main branch. For
[signoff](#stop-paying-twice) you need `push` for all branches instead.

## Stop paying twice

**Signoff** marks a commit that passed here, and your workflow skips its jobs for such a commit. Use it when
all your required checks can run on your laptop. If one of them only runs in hosted CI, commits don't get the
mark, and hosted CI runs as always.

**Today only a push by Claude Code or Codex gets the mark.** If you type `git push` yourself, hosted CI runs as always:
the mark is part of the commit, and git's hook can't change a commit that is being pushed.

Know this, too: **it is an honor system.** Anyone who can push can write the mark by hand. Use it where you
trust the people who push, and keep CI on your main branch for releases and deploys.

### 1. Turn it on, on your computer

<!-- run contains="signoff" -->
```sh
preci add signoff
```

### 2. Change your workflow

This prints a whole workflow with the condition, to copy from:

<!-- run contains="Preci-Verified" contains="tree_id" -->
```sh
preci signoff
```

Put the `if:` line on each job that your local checks replace:

```yaml
on:
  push:

jobs:
  checks:
    if: ${{ !contains(github.event.head_commit.message, 'Preci-Verified:') || !contains(github.event.head_commit.message, github.event.head_commit.tree_id) }}
    runs-on: ubuntu-latest
```

- **Leave it off** jobs that do something your laptop doesn't: deploys, releases, other operating systems.
- **Start the workflow on `push` only**, so take out `pull_request`. The runs still show up on the pull request. With `pull_request` as well, GitHub reports the job a second time as
  skipped, and skipped counts as passed, next to a push that failed.
- **Pull requests from forks** don't start a `push` workflow in your repo. If you take them, add the second
  workflow file that `preci signoff` prints below the first.

### 3. Let your agent push

You need the part for [Claude Code](../agents/claude-code.md) or [Codex](../agents/codex.md). When the agent pushes and
everything has passed, preci adds the mark to your last commit. You see it in the message of the commit:

```sh
git log -1
```

The agent has to commit first and then run `git push` as a command of its own. After `git commit && git push` in one
command, preci says `not marked`, and hosted CI runs.

After your own `git push`, preci only posts a commit status with the name `preci` for the people who review. No job skips
because of it.

GitHub starts no runner for a skipped job, and counts it as passed, also where it is required. After a merge,
CI runs once more on your main branch, unless a squash or rebase merge kept the message and has exactly the
files that were checked.

### When a commit is marked

Only when nothing is left for hosted CI to find:

- **Every required check passed, or the change doesn't need it** (`paths`, `when`). A check that only runs in
  hosted CI, is for another operating system or is turned off means no mark, and preci names it. If hosted CI
  should run it for each commit, don't let its job skip, and set `required: false` for the check.
- **The checks ran with exactly the files of the commit.** A new file that you forgot to add means no mark.
  Files that git ignores are not looked at. In a sparse checkout there is no mark while files of the commit
  are missing on your computer. An edit that you hide from git with `git update-index --skip-worktree` means
  no mark, too.
- **A remote has the commit that your change starts from**, if a check was skipped because the change doesn't
  need it. For the first push of a repo, push your main branch first.
- **The commit isn't on a remote yet**, no tag names it, and git would sign it again if it is signed.

The status needs the `gh` command, logged in, and a GitHub remote.

### When the mark is old

The mark holds the id of the run and the tree id, git's id for the files of a commit. An amend, a rebase, a
squash, a cherry-pick or `git commit -C` can take the message along to other files. The condition above doesn't
skip such a commit, and preci takes the old mark off before a push. If it can't, it stops the push and says
what to do. To take it off yourself, run `preci signoff --clear`.

Of several commits in one push, GitHub looks at the last one.

### Turn it off

<!-- run -->
```sh
preci remove signoff
```

Commits get no mark from now on. The condition in the workflow then skips nothing, so you can take it out
later.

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
  your CI jobs. It assumes that each of these commits would have started the jobs once. Jobs that signoff skipped are not in it.

preci shows no minutes before it knows how long a job takes. With the part `ci` it reads your recent
successful runs with `gh`. Or tell it:

```sh
preci stats --job "test=8m"
preci stats --price 0.006      # what your runner costs per minute
preci stats --since 30d
```

It shows money only when you give the price and the repo is not public. Take the price from your own plan.

## When this doesn't help

- A **passing** push still starts your workflows, unless you use signoff.
- Release and deploy jobs stay hosted.
- `git push --no-verify` skips the git hook.

## Next

- Everyone in the team: [Set up a team](../getting-started/team.md)
- Which steps can run on a laptop at all: [Use it with GitHub Actions](github-actions.md)
- For marks that nobody can write by hand: [Run your own server](../getting-started/org-self-host.md)
