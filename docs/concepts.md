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

Your `.preci.yml` is compared with the one on the base. If they differ, `preci run` uses your copy and
the run is marked `modified`. A push is checked with the one on the base.

## Changes to the checks

A change to the checks counts once it is merged. So a push whose commits change only CI files goes
ahead without running the checks, and says so. The test guard still names what the change weakens.

These are the CI files:

- `.preci.yml`
- `.gitlab-ci.yml`, and `.yml` or `.yaml` files directly in `.github/workflows/`
- in a central repo with shared checks: `org.yml`, `quarantine.yml`, and the files in `teams/` and
  `repos/`

preci compares the files of your branch with those of the base. A file that is moved counts in both
places. If anything else changes, or if preci can't tell, the checks of the base branch run. That is
also so when an agent commits and pushes in one command. A push that breaks a good `.preci.yml` is
held, because once it is merged nobody's checks could run.

The first `.preci.yml` of a repo has nothing on the base to be compared with. Until it is merged,
pushes with other changes are checked with it as it is written.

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
| `block` | The push is stopped. |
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
- `BASE-FAILING`: the same failure was seen on the base branch. It still fails the run.
- `FLAKY`: the test has both passed and failed on the same inputs. preci reruns failed tests to
  find this out. [What that means for the push](guides/flaky-tests.md)

`could not start` means a program the check needs is not installed, or its folder does not exist.
It says nothing about your code. The check still counts as not passed, so in `mode: block` the push
is stopped. The digest names the program and the command to run once it is installed.
If the log has other errors too, the check did run: they are shown as failures, next to the missing
program.

A label is only as good as the history preci has. It runs up to five failing tests on a clean copy of the base
branch to learn about them.

## Memory

All preci runs of your user share one memory budget. A check that doesn't fit waits for its turn. When memory runs out,
the report says `NOT CHECKED`, which is never a pass. [Memory](guides/memory.md) has the rules, and the table that says
when the push goes ahead.

### Your own commands

`preci -- <command>` runs any one command with the same protection, also outside a git repo:

```sh
preci -- cargo test --workspace
```

- It shares the budget and the line with all checks, gets the same limits for its workers and the same
  lower priority. preci remembers how much memory it needed.
- Input, output and exit code are those of the command. In Git Bash a program that a signal ended gives 128 plus the
  number of the signal, as it does there without preci. preci writes only to stderr, and only when the
  command has to wait, gets fewer workers or is stopped.
- When memory runs out, preci stops the command and ends with exit code 3. It says that this is no
  failure of the code, what used most of the memory, and what to run next. That is never a pass.
- A build, test or lint that preci knows then runs once more, alone and with fewer workers. That happens only
  if the first try can't change the second: no input from a pipe or a file, and nothing written yet to a file.
  If stdout or stderr is a pipe, preci can't tell, so there is no second try. Any other command can have
  changed something, so it never runs twice. Without a second try the next run gets fewer workers.
- If the command fails by itself while little memory was left, its own exit code stays, with a hint.
- It is no run of the checks: it isn't in `preci status`, and doesn't count for a push, a saved pass
  or a signoff.
- The command ends when the shell or the agent that started it does. preci says so, with exit code 3. With
  `nohup` in front the command goes on. If you started the agent itself with `nohup`, preci can't see
  another `nohup` on macOS and Linux, and stops the command when the agent ends.
- On Windows, preci can miss that the agent was killed when one Git Bash runs inside of another. Windows
  doesn't know there who started what. Then the command goes on to its end. End it in the Task Manager.
- When the command has ended by itself, preci leaves alone what it left running, such as the servers of Gradle,
  MSBuild or sccache.
- Both ends of a pipe may use preci: `preci -- a | preci -- b` don't wait for each other.
- Nothing waits for a dev server or a watcher that preci knows, such as `npm run dev`. preci can't know every
  server, so start servers without it. If something waits for one, the line says so at once.
- The time in the line, up to 10 minutes, counts for the time limit of an agent's shell tool. If the agent
  gives up, the command ends too.
- On macOS and Linux the command gets a session of its own. It can read what you type, and Ctrl C reaches
  it. It can't open `/dev/tty`, so a program that asks for a password there fails at once, and Ctrl Z
  doesn't pause it.
- `preci run` never takes a command. It runs the checks of the repo and nothing else.

The permission rules of an agent are about the command as it is typed. A rule for `npm test` says nothing
about `preci -- npm test`. For Claude Code, preci
[keeps to your rules by itself](agents/claude-code.md#your-permission-rules), and starts nothing when one could be about
the command. It can't read the rules of other agents, so there allow only whole commands behind `preci --`.

`preci add memory` lets [Claude Code](agents/claude-code.md#safe-builds) do this by itself.

## Long runs

When a coding agent's shell is about to stop waiting, the run goes on in the background, and `preci wait` takes it up.
[When an agent is cut off](guides/long-runs.md)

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

- A failure that already exists on base still stops the push.
- The git hook does not check a push of a commit other than `HEAD`.
- An agent's `cd <path> && git push` and `git -C <path> push` are checked in that folder. With a
  variable in the path, or a `cd` that may not happen (in an `if`, after `||`), preci checks the
  current folder and says that the other was not checked.
- The agent hook reads the command, not what it starts. It misses a push in a script, in a `trap`,
  behind a git alias or a variable (`$GIT push`), and `git send-pack` and `git subtree push`. The git
  hook (`preci add git-hook`) sees all of these.
- The git hook checks your working tree as it is, including uncommitted changes.
- `git push --no-verify` skips the git hook.
- Hooks fail open: if preci itself breaks or runs past 25 minutes, the push goes ahead.
- Checks run directly on your machine, not in a sandbox.
- A local pass says nothing about other operating systems.

## Next

- [How it works, and what it touches](how-it-works.md)
- [Choose your checks](guides/checks.md)
- [Troubleshooting](troubleshooting.md)
