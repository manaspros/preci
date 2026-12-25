# Concepts

The ideas behind preci, each in a few lines: what a check is, what your change is compared with, what the labels and
modes mean, and what a pass is worth. For a task, take a [guide](README.md#guides).

## Checks

A check is a command. preci runs the checks that have no dependency on each other in parallel, and
runs all of them even after one fails.

preci takes the first of these that gives it checks:

1. `.preci.yml`. See the [reference](reference/config.md).
2. A CI entry point: `bin/ci`, `make ci`, `npm run ci`, `just ci` or `mise run ci`.
3. The `run:` steps of `.github/workflows/` that are checks. See
   [below](#steps-of-a-workflow). It does not emulate `uses:` actions.
4. Common scripts and conventions, such as `npm test`, a Makefile target, `cargo test`,
   `go test ./...` or `pytest`.

### Steps of a workflow

Workflow steps are written for a machine that is thrown away. preci runs a step on your computer only if it knows every
command in it, and each one is a check or does no harm. All others get `where: remote`: only hosted CI runs them.
[Which steps run here, and why](guides/github-actions.md#why-a-step-stays-on-github)

A workflow that only starts for some files (`on.push.paths`) gives that list to its checks here. This
happens only if GitHub skips the workflow in the same cases: every trigger for a push or a pull
request must have the same plain list. With `paths-ignore`, with a `!` or another special sign, or
with different lists, the checks have no `paths` and always run. `*` also matches a `/` here, so a
check can run more often than on GitHub. A saved pass then depends only on those files, too. If a
check also reads others, add them to its `paths` in `.preci.yml`.

### Shell commands

A check with `shell: true` is a text for a shell:

- Several lines run in bash with `-e -o pipefail`: the check ends and fails at the first line that
  fails, also inside a pipe. Without bash, macOS and Linux use `sh -e`.
- One line runs in `sh`. On Windows it runs in `cmd`, unless it uses something that `cmd` doesn't
  know, such as `$NAME`, `'...'`, `[ ... ]`, `export` or `./script`. Then it runs in bash.

On Windows, bash is the one that comes with Git for Windows, never the one of WSL. That also holds for
`run: [bash, script.sh]`. If it isn't there,
the check doesn't start and says so. It never counts as passed.

### When a pass is reused

A check that passed doesn't run again while nothing that preci knows of has changed. It is then
`cached`. What preci compares:

- the files the check watches (`paths`, or all of them), as committed and as edited, with their modes
- new files, unless git ignores them
- submodules and `.gitattributes`
- the check's own lines in `.preci.yml`, and the variables in its `env`
- the version of preci

It doesn't notice a change of anything else:

- files that git ignores, such as `.env`, `node_modules` or build output
- installed programs, such as another version of node. A version that a file in the repo pins, such as
  in `Cargo.lock`, `package-lock.json` or `rust-toolchain.toml`, is noticed.
- branches and tags, the network, the clock, and files outside of the repo

After such a change, run the checks all the same:

```sh
preci run --fresh               # every check
preci run --fresh --only unit   # one of them
```

It takes no saved pass and saves the new ones. Evals run again too, and those that call a model can
cost money: name the checks with `--only` if you don't want that. If a check fails, its old pass is
gone too. A check
whose `paths` no changed file matches is still skipped, unless you add `--all` or name it with `--only`.
Agents use `fresh` in the MCP tool `preci_rerun`.

## Results that count

When a check has to run, those in
its `depends_on` run first, also if they passed before: what they left on the disk can be gone, or be
of other files.

If you commit, or edit a file that is in the commit, while the checks run, the result does not cover
your code as it is now. The run then exits 1, names what changed and asks you to run it again. Files
that are not in the commit do not have this effect, because checks often write reports.

If a check rewrites a file that is in the commit, such as a `coverage.xml` with a timestamp, only the
first run is refused. When the same files change in the next run of the same checks, preci takes them
for the checks' own output: the run counts, and a note names the files. To avoid the first refusal,
have the check write the file only when its content changes, or take it out of git.

## Base branch

preci compares your change with the merge-base of `HEAD` and your default branch. The default
branch is the first of these that exists:

1. The branch `origin/HEAD` names.
2. `origin/main` or `origin/master`.
3. The remote branch your local `main` or `master` follows.
4. Your local `main` or `master`.

Before it runs checks (a push, `preci run`, `preci fix`, the agent's run tool), preci asks the remote where
that branch is now. It asks at most every five minutes (one minute after a failure), takes at most ten seconds and never asks for a password. It gets the new
commits, but moves no branch of yours, `origin/main` included, and changes no file. If the remote
can't be asked, the push goes on with what is known, and the result says how old that is. A fetch that
takes longer goes on in the background, and a later push uses it. After you change the address of the
remote or the default branch, preci asks again at once. With an
[org server](getting-started/org-self-host.md), the signed run asks the remote itself.

In a fork, the pull request goes to the repo you forked. If that repo is one of your remotes, such as
`upstream`, its default branch is the one that counts. preci asks GitHub once a day with `gh` which
remote it is. Without an answer, `origin` counts.

Two commits matter from then on:

| For | preci uses | Because |
| --- | --- | --- |
| The checks of a push | the newest commit of the default branch | Everybody then runs the same checks, however old their branch is. |
| What you changed, the test guard, and "already fails on base" | the merge-base | What others merged since is not your change, and your branch doesn't have it. |

If the default branch has commits that yours lacks, the result says how many and the command that gets
them. If merging them would conflict, it names the files. Neither holds a push.

In a repo without a remote, work on `main` itself has nothing to be compared with. The run then
reports no base, and no failure is labelled as failing on base. The test guard still compares
uncommitted changes with the last commit.

A check with `paths` runs only when your change touches one of them. When the base is `HEAD` itself,
or there is no base, preci cannot tell what your change is, so every check runs. A skipped check is
never counted as passed. If every check was skipped, the run says that nothing needed to run.

`preci run --all` runs every check that can run here, whatever changed, and a check that you name with
`--only` runs too. What passed before with the same files still counts, unless you add `--fresh`. A check
doesn't run if it is off, has a false `when`, is for another operating system, or runs only in hosted CI
or on a build host that isn't there. Commands that wait for your approval still wait. The answer names
what didn't run. A push runs only what its changed files need.

A push is checked with the `.preci.yml` that is on the default branch now. `preci run` uses it too,
unless you edited the file on your branch: then your copy runs, and the run is marked `modified`. If
the newest one has a mistake or isn't on your computer, the one from the merge-base is used, and the
result says so. If nobody can tell what is in it, the push waits, with the command that gets the file.

In a repo without `.preci.yml`, the workflows are read from the default branch in the same way. If your
branch changes a workflow too, or a new one can't be read, the workflows of your branch count, and the
result says so. What their steps run, such as the scripts in `package.json`, is always what your branch has.

What only the default branch has runs [after a person agreed to it](#new-commands).

## Changes to the checks

A change to the checks counts once it is merged. So a push whose commits change only CI files goes
ahead without running the checks, and says so. The test guard still names what the change weakens.

These are the CI files:

- `.preci.yml`
- `.gitlab-ci.yml`, and `.yml` or `.yaml` files directly in `.github/workflows/`
- in a central repo with shared checks: `org.yml`, `quarantine.yml`, and the files in `teams/` and
  `repos/`

preci compares the files of your branch with those of the base. A file that is moved counts in both
places. If anything else changes, or if preci can't tell, the checks of the default branch run. That is
also so when an agent commits and pushes in one command. A push that breaks a good `.preci.yml` is
held, because once it is merged nobody's checks could run.

The first `.preci.yml` of a repo has nothing on the base to be compared with. Until it is merged,
pushes with other changes are checked with it as it is written.

## Checks that only hosted CI has

Someone may add a check to a workflow and forget `.preci.yml`, or change its command there. preci
compares the workflows on the default branch with how they were when `.preci.yml` last changed on that
branch. It names a check that is new or has another command since then, once. `preci propose --update`
opens a pull request that adds it to `.preci.yml`. Of a check that changed, it replaces only what the
workflow says: `run`, and the folder, the variables or the place if those changed. Your comments and
settings, such as `paths` and `timeout`, stay.

A check that was in the workflows when `.preci.yml` last changed, and isn't in it, counts as left out
on purpose, whatever that change was about. preci doesn't name it, nor one in `disabled`, nor one whose command you wrote yourself.

## Shared checks

`shared: acme/ci-checks` in `.preci.yml` names a central git repo whose checks run here as well. The
key counts only on your default branch, so a pull request can't point to another repo.

preci keeps a copy of the central repo's default branch and looks for a new version at a run, at most
every five minutes and for at most ten seconds. It uses your own git access and never asks for a
password. If it can't look, it uses the copy and says how old it is. Fetching runs nothing from that
repo and writes none of its files to a working folder.

The shared checks run on your computer as you. preci shows them and asks a person once, before the
first run and when a command is new. If the history of the central repo no longer contains the version
you use, someone rewrote it or another repo took its name. preci then keeps the old version until a
person agrees with `preci approve policy`.

An [org server](getting-started/org-self-host.md) is optional. If a repo names one, its signed policy
counts instead of `shared`, and preci says so.

## New commands

Commands from the default branch, from shared checks or from an org run on your computer as you, and
others write them. So a command that is new there waits until a person looked at it, whether it comes
from `.preci.yml` or from a workflow.

The commands that your checkout already has when preci first sees the repo need no approval. That is
the `.preci.yml` in your folder and the one your branch began with. What only the newest commit of the
default branch has waits also the first time. Workflows in your checkout never ask.

While newer checks in your own `.preci.yml` on the default branch wait, the checks that were approved
earlier run as a whole and decide about the push:

- It is the `.preci.yml` as it was then, with its commands, paths, variables, reports and what needs
  what. Nothing of the newer file is mixed in. A check that the newer file removes still runs.
- The set is the one that a person approved, or the first one preci saw, whose commit is the newest
  on the default branch. A run says that newer checks wait, and how to approve them:
  `preci approve policy`. A person runs that in a terminal. An agent can't.
- Such a run never counts as verified. The commit isn't marked as checked, so hosted CI runs.

Nothing runs and the push is held when there is no such set: nothing was approved yet, the file of
approvals can't be read, the commit of the set isn't part of the default branch, or two sets lie on
different lines of its history. The same after seven days of waiting, and when shared checks or an
org's policy wait. A set approved with an older preci says nothing about its commit, so approve once.

`preci verify` and an org's signed results need the newest checks, so they wait for the approval.
`preci status` shows what waits, and `preci propose` says so when a change will ask for it.

## Checks that are off

`disabled` lists checks that don't run, each with a reason. A file can turn off its own checks and
those of files below it: `org.yml`, then `teams/`, then `repos/`, then `.preci.yml`. A check that is
off above stays off when a lower file brings one of that name.

A check that is off is listed as off, with the file and the reason. It never counts as passed. If
another check runs the same command under a new name, preci says so.

## Modes

`mode` says what a failing check does:

| `mode` | On a failing push |
|---|---|
| `block` | The push is stopped, unless the base [fails in the same way](#old-failures). |
| `warn` | The failure is reported. The push goes ahead. |
| `async` | The checks start in the background. The push goes ahead at once. |

`guard` says what a [test guard](#test-guard) finding does:

| `guard` | On a push with a finding |
|---|---|
| `block` | The push is stopped until the change is undone or a person approves it. Not in `mode: async`, where the push has already gone. |
| `warn` | The finding is shown. It does not stop the push. |

| Your setup | `mode` | `guard` |
|---|---|---|
| No `.preci.yml` | `block` | `warn` |
| The file `preci init` writes | `block` | `warn` |
| A `.preci.yml` without `mode` | `block` | follows `mode` |

With no `.preci.yml`, or with the file `preci init` writes, a finding is only shown. In a file
without a `guard` line, `mode: block` also blocks on findings. Set
`mode: warn` if a failing check should not stop a push. `async` never stops one.

## The digest

The digest is the short report your agent gets. It is at most about 400 tokens. It lists guard
warnings, then new failures, then failures without a label, then failures that also happen on base,
then flaky tests. Its last line says how to get more.

- `NEW`: caused by your change, as far as preci knows. The check or the test passed on base, or
  there is no base to compare with.
- No label: preci has not seen how base does, so the failure may be older than your change.
- `BASE-FAILING`: the same failure was seen on the base branch. See [Old failures](#old-failures).
- `FLAKY`: the test has both passed and failed on the same inputs. preci reruns failed tests to
  find this out. [What that means for the push](guides/flaky-tests.md)

`could not start` means a program the check needs is not installed, or its folder does not exist.
It says nothing about your code. The check still counts as not passed, so in `mode: block` the push
is stopped. The digest names the program and the command to run once it is installed.
If the log has other errors too, the check did run: they are shown as failures, next to the missing
program.

A label is only as good as the history preci has. It runs up to five failing tests on a clean copy of the base
branch to learn about them.

## Old failures

If all that fails was already broken on the base branch, the push goes ahead with a warning. It names
the check, and the commands to look at it and to repair it. Agents are told to leave it alone unless
someone asks. This holds for lint, types, tests and builds, in every agent's hook and in the git hook.

It is still no pass. The check stays failed, `preci run` exits with 1, and the commit isn't marked as
checked, so hosted CI runs.

preci runs the failed check on the base commit to find out, in a temporary worktree. It compares
finding by finding: the file, the rule or the test, and the message. Only the line may differ. One
finding that is not on the base holds the push, and so does a second one of the same kind.

The push is also held when preci can't tell, and it says why:

- The check does not finish on the base. All checks together get five minutes there. A build starts
  from nothing in the worktree, so a large one can take longer.
- The output can't be compared. preci needs a report file, a `parser`, or errors as cargo and rustc
  print them.
- The check needs another check (`depends_on`), or it ran on a build host.
- The change edits a file such as `package.json`. The worktree uses the packages that are installed now.
- The check prints another error, or ends with another exit code.

A build that stops at an old error can hide a new one behind it. The push goes ahead then, and the
warning says what was not checked.

A passing run never waits for this, nor does one that fails for something known to be new. The answer
for a base commit is kept for a day. `preci run --fresh` asks again.

A check that an org's or a central repo's rules require counts as before: it holds the push, even if
the base fails too.

## Memory

All preci runs of your user share one memory budget. A check that doesn't fit waits for its turn. When memory runs out,
the report says `NOT CHECKED`, which is never a pass. [Memory](guides/memory.md) has the rules, and the table that says
when the push goes ahead.

## Long runs

When a coding agent's shell is about to stop waiting, the run goes on in the background, and `preci wait` takes it up.
[When an agent is cut off](guides/long-runs.md)

A hook holds a push for at most 25 minutes. Then it stops the checks that still run. What was done
by then counts: a check that failed stops the push. Otherwise the push goes ahead, and preci says
`not checked: over 25 minutes` with the names of the checks that were not finished. They never count
as passed, and the commit gets no signoff mark.

Each pass is saved the moment its check is done. So when a run is stopped, by this limit, by an agent
or by you, the next one goes on where it stopped. preci also names the check that took longest. If it
is always too slow for a push, leave it to hosted CI:

```sh
preci ci-only e2e          # sets `where: remote` in .preci.yml
preci ci-only e2e --undo
```

For a push that counts once `.preci.yml` is merged to the default branch, which `preci propose` can
ask for.

## Logs and search

Full logs stay on your machine, in `preci/` inside your repo's git folder. `preci search` and
`preci log` read them, and so do the [MCP tools](reference/mcp.md). preci keeps the last 50 runs, up
to 500 MB.

## Test guard

The guard looks for changes that make checks pass by weakening them:

- fewer tests run than on base
- new skip, only, xfail or ignore markers
- deleted test files or tests
- fewer assertions in changed tests
- edits to `.preci.yml`, CI workflows and test or lint config
- new lint or type suppressions

It works from text patterns, so it can miss things and can flag honest changes. It also reads files
that git was told to skip (`git update-index --skip-worktree`), but not what a `clean` filter keeps
out of the commit. `preci explain
<rule>` explains a rule. It is on by default. `preci remove guard` turns it off.

## Approving a guard finding

An approval is only needed when the guard blocks. A person runs `preci approve <run>` in a terminal and types back a code that preci shows there.
The approval covers only that exact state of the repo.

This stops an agent that runs commands without a terminal. The approval file is not tamper-proof
against a local user who writes it by hand.

## Flaky history

preci records how each failing test did. `preci history <test>` shows it. `preci remove flaky`
turns it off and deletes the history of this repo.

## Hosted failures

`preci ci` gives the short report also for a failed GitHub Actions run.
[Read a hosted failure](guides/github-actions.md#read-a-hosted-failure)

## Fixes

`preci fix` repairs what a formatter or linter found, and `preci fix --undo` takes it back. A push never starts a fix.
[Repair formatting and lint](guides/fixes.md)

## Stats

`preci stats` counts the pushes that preci held back and estimates the hosted minutes, on this computer only.
[See what you saved](guides/ci-cost.md#see-what-you-saved)

## Trust

| Level | How a local pass reaches the PR | What it proves |
|---|---|---|
| `signoff` | A `Preci-Verified:` commit trailer and a `preci` commit status posted with your `gh` login | Only that the person who pushed says the checks passed. It is an honor system. |
| `verified` | `preci verify` checks a clean copy of the commit and signs the result. Your [org server](getting-started/org-self-host.md) checks the signature and posts `preci/verified`. | Who claimed which result, for which commit, with which approved checks. Not that the run was honest: the developer controls the computer. |

How to use the first is in [Stop paying twice](guides/ci-cost.md#stop-paying-twice).

## Other limits

- The git hook does not check a push of a commit other than `HEAD`.
- An agent's `cd <path> && git push` and `git -C <path> push` are checked in that folder. With a
  variable in the path, or a `cd` that may not happen (in an `if`, after `||`), preci checks the
  current folder and says that the other was not checked.
- The agent hook reads the command, not what it starts. It misses a push in a script, in a `trap`,
  behind a git alias or a variable (`$GIT push`), and `git send-pack` and `git subtree push`. The git
  hook (`preci add git-hook`) sees all of these.
- The git hook checks your working tree as it is, including uncommitted changes.
- `git push --no-verify` skips the git hook.
- Hooks fail open: if preci itself breaks, the push goes ahead.
- A push waits at most 25 minutes for its checks. See [Long runs](#long-runs).
- Checks run directly on your machine, not in a sandbox.
- A local pass says nothing about other operating systems.

## Next

- [How it works, and what it touches](how-it-works.md)
- [Choose your checks](guides/checks.md)
- [Troubleshooting](troubleshooting.md)
