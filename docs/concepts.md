# Concepts and limits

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

Workflow steps are written for a machine that is thrown away. preci runs a step on your computer
only if it knows every command in it, and each one is a check or does no harm. Checks are tools for
tests, lint, formatting, types and builds, and scripts whose name says so, such as `npm run lint`,
`make ci` or `./scripts/ci.sh`. Installing packages into the repo, as `npm ci` does, is fine too.

Everything else gets `where: remote`, which means that preci doesn't run it here:

- steps that publish, deploy, push, upload or notify
- steps that install software, change settings, or name a path outside the repo
- steps of a job that has an `environment:` or is named after a deployment or release
- steps of a job with `services:` or `container:`, steps after one that starts a database, such as
  `docker compose up`, and steps that get the address of a database on `localhost`. Here that could be
  your own database. Formatters, linters and type checks such as `cargo clippy` or `eslint` run here
  all the same
- steps that use production or staging settings, or another computer. `NODE_ENV=production` is fine
  for a build
- steps that change your files, such as `prettier --write` or `eslint --fix`. `preci init` names the
  form that only checks. To repair files, use `preci fix`
- steps that need a value or a condition that only GitHub knows, or use a variable
- steps for another shell than `bash` or `sh`, or that `cmd` on Windows would read differently
- steps that preci can't tell apart from these

Words count wherever they stand: in an argument, in the name of a script and in the name or value
of an environment variable. So `make build PUSH=1`, `mvn verify -Pdeploy` and `npm run build:s3` don't
run here. Options and variables that preci doesn't know to be harmless keep a step from running here,
too. A program that starts another one, such as `npx` or `coverage run`, is judged by what it starts. A script of your repo may only have arguments that name a check, too.

One such command is enough for the whole step. `preci init` lists such steps under "Only hosted CI runs
these" with the reason, and writes them to `.preci.yml` with `where: remote`. If one can run here after
all, delete that line. Only a step that is known to check nothing, such as `git config`, `apt-get
install` or `npm publish`, is counted and not saved. If a step installs
something and then runs a check, such as `pip install` and `pytest`, `preci init` names the check,
and you can add it as a check of its own. What `.preci.yml` says is never changed or second-guessed.

`always()`, `success()` and `!cancelled()` are no conditions, because the step runs whenever nothing
goes wrong. A step for `failure()` is left out. If an environment variable has a value that only
GitHub knows and the step's text doesn't mention it, the check runs without that variable, and
`preci init` says so.

A step with several lines runs in bash and ends at the first line that fails, as on GitHub. See
[Shell commands](#shell-commands).

For `npm run lint` and the like, preci also reads the script in `package.json`, with its `pre` and
`post` scripts and those that it runs. A script that changes files or publishes doesn't run here:
for `eslint . --fix`, `preci init` names `npx eslint .`. Scripts of other packages in a workspace
(`--filter`, `-r`) are judged by their name.
A script behind `run-s`, `npm-run-all`, `concurrently` or `turbo` isn't read, so an `eslint --fix`
behind one of them still runs here. If you have that, write the check in `.preci.yml` yourself.

A Makefile target is judged by its name only, and so are other scripts: if your `make test` also
publishes something, write your own checks in `.preci.yml`.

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
whose `paths` no changed file matches is still skipped. Agents use `fresh` in the MCP tool
`preci_rerun`.

## Results that count

A passing check is not run again while its inputs stay the same. When a check has to run, those in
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
  find this out.

`could not start` means a program the check needs is not installed, or its folder does not exist.
It says nothing about your code. The check still counts as not passed, so in `mode: block` the push
is stopped. The digest names the program and the command to run once it is installed.
If the log has other errors too, the check did run: they are shown as failures, next to the missing
program.

A label is only as good as the history preci has. It runs some failing tests on the base branch in
a temporary worktree to learn about them.

## Memory

A build or a test run can need more memory than your computer has left. preci starts a check only
while it fits.

- It looks at the free memory and the cores before each check. The most a check used on
  this computer in the last 14 days counts. For the first time preci guesses by the kind of tool. Some memory stays
  free for your other programs. One check can always run.
- All preci runs of your user share one budget, in every repo and worktree. A check that has to wait
  says its place in the line and what it waits for. The line is first come, first served. A check
  that fits may pass one that doesn't fit yet, but at most three times. `preci status` shows what runs now. After 10
  minutes behind other runs, a check gives up. Two runs of the same commit share one result.
- A check's tools get fewer workers when several checks run at once. preci sets only variables that
  the tools document, and never one that you or the repo has set. `preci explain memory` lists them.
  Your own number of cargo jobs wins, whether it is in the command (`-j`), in `CARGO_BUILD_JOBS`, or
  in a cargo config of the repo, a folder above it or your home folder. preci still starts such a check only when it
  fits, and stops it before the computer runs out of memory.
- Checks run with a lower priority than your other programs, so beside other heavy work they take
  longer. On Windows a low priority can mean no processor time at all, above all on battery. A check
  that gets next to none for 10 seconds goes on with normal priority.

A check that seems to run out of memory runs once more, alone and with fewer workers, and preci
remembers the lower number for 14 days if it passes. That pass is a normal one only when preci itself
measured the shortage the first time: free memory was low, preci stopped the check, or the check
reached its own `memory` limit. Words such as `MemoryError` or an exit code such as 137 prove
nothing. Then the first failure counts, with a hint about memory, and only `rerun_failed` can show it
as flaky. When the first try also found another problem, it doesn't run again for memory.

If memory runs out in the second try too, the check has no result. The digest says `NOT CHECKED` and `not enough
memory` or `not enough disk space`. Such a run never counts as a pass and is never signed off.
When this computer was really short, the push goes ahead, so that hosted CI checks it. Otherwise
it waits like any failure:

| What happened | The push |
|---|---|
| The computer ran out of memory or disk space, and nothing else is wrong | goes ahead, not checked |
| Another check failed | is stopped |
| The output has another error that the shortage doesn't explain | is stopped |
| The output speaks of too little memory or disk space, but preci didn't measure it | is stopped |
| The check went over its own `memory` limit, or a tool over a limit of its own | is stopped |
| The check suddenly needs over twice as much as before, and over 1 GB more | is stopped |
| `on_no_resources: block` in `.preci.yml`, in the shared checks or in the org's policy | is stopped |

A change can't loosen `on_no_resources` for itself. `memory: 4GB` on a check stops that check, and
nothing else, when it uses more.

preci never holds a `git commit`.

## Long runs

The shell tool of a coding agent stops waiting after some time. Shortly before that, `preci run`
and the git hook hand the run over: it goes on in the background, and preci prints its id and the
command that waits for it. The exit code is 3. A push is held until the checks are done, and the
next push of the same commit takes the result, also when it is `NOT CHECKED`. When a run was killed,
`preci wait` says so.

| Agent | preci hands over after |
|---|---|
| Claude Code | `BASH_DEFAULT_TIMEOUT_MS` or 2 minutes, less 15 seconds |
| Codex | 8 seconds, because a command gets 10 seconds unless the model asks for more |
| Others | 105 seconds |

Set `PRECI_AGENT_TIMEOUT`, such as `5m`, if your agent waits longer or shorter. If the agent is
stopped before that, the checks stop too. A run that is silent for 30 seconds says that it is still
going.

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

This is a part: `preci add ci`, and `preci remove ci` to take it out. Some failures happen only
in hosted CI. `preci ci` reads them through your own `gh` and gives the same digest as a local
run: which job, which test, file and line, and the local check that does the same thing.

```sh
preci ci              # this branch
preci ci 42           # pull request 42
preci ci --wait       # wait for the runs, then one line
```

A run id or the URL of a run or pull request works too. Exit codes: 0 passed, 1 failed or nothing
ran, 3 no result yet.

For a branch, only the runs of the commit that is checked out count. Right after a push GitHub still
lists the runs of the commit before; `--wait` waits for the new ones. If the commit isn't pushed,
preci says so at once. With several workflows, it is a pass only when every run that GitHub has begun
for the commit is done. With a pull request number, the commit is the one GitHub names, and for a
moment after a push that can still be the one before: check out the branch and run `preci ci --wait`
without a number.

When signoff made hosted CI skip a commit or some of its jobs, `preci ci` says that the commit was
checked here, and by which run. That is a pass only if this computer has that run, it was green, and
it checked exactly the files of the commit. Otherwise the message of the commit is only a claim:
exit code 3, also when all the other jobs passed.

`--wait` tries again when GitHub gives no answer, until its `--timeout`. It ends with 3 after two
minutes without any run, because perhaps no workflow runs for the commit. An error that stays, such
as a `gh` that isn't logged in, ends it at once with 1, and the message says that this is nothing
about hosted CI.

The full log is kept with your local runs, so `preci log` and `preci search` find it. A hosted
run never counts as a local run. Agents get the same through the MCP tool `preci_ci`.

Only the step that failed is read. Its command and `env:` lines and the runner's warnings are
never taken for the failure. A job GitHub never started has no log: preci shows the reason GitHub
gives, or says that it gives none, and `preci run` runs your checks without hosted minutes.

A log can come from a stranger's pull request. preci strips control characters, hides what looks
like a secret (not every secret has a recognisable shape), and says that the text is data. It
never suggests a command taken from a log: only your own checks. A failure that the last run of
the default branch also has is marked `BASE-FAILING`; when that run cannot be read, nothing is
marked. Without `gh`, when `gh` is logged out, or when GitHub has dropped the log, preci says so
and what to run.

## Fixes

`preci add fix` turns on `preci fix`. When a formatter or a linter fails, the digest then names it as
the next step. It runs the check's own `fix` command, or finds one for prettier, eslint, ruff, black,
gofmt, `cargo fmt`, `cargo clippy` and biome. Then it shows which files changed and runs the check
again. Without a name, `preci fix` repairs what failed when the checks last ran in this folder. A
push never starts a fix.

```yaml
checks:
  format:
    run: [npm, run, format:check]
    fix: [npm, run, format]
```

Commit what the fix changed before you push. Until then the check passes in your folder and still
fails for the commit, so the hook holds the push, names the files and says how to commit them. preci
remembers them from one fix to the next, also when you edit them again or keep a fix that was cut
short, until a commit has them or an undo takes them back. `git push --no-verify` pushes all the same.
Other changes that are not committed don't hold a push; the hook says how many there are.

Before it starts, preci saves your files and what is staged, untracked files included. `preci fix
--undo` puts them back to the byte, and a second `--undo` brings the fix back. The undo stops and
names the files when some of what it would replace may not come from the fix: you edited a file since
then, the file is outside the `paths` of the check, or the fix was cut short. `--force` goes on all
the same. No other fix starts then until you bring back what it took out, or give it up with `preci
fix --keep`.

Nobody else should work in the folder during a fix. For a check without `paths`, preci can't tell
their changes from those of the fix, and an undo takes them out as well. So every undo leaves copies
of the files it took out in a folder of their own, and says which files and where. The last five of
these folders stay, also after `preci remove fix`, which names them. Files that git ignores and files
outside the repo are not saved.

After an undo, the runs since the fix no longer count, so `preci fix` repairs the same failure again.

A fix that changes a test, a CI file or another protected file is named, and with `guard: block`
`preci fix` exits with 2. For a test, everything but its layout counts as a change.

## Stats

`preci add stats` starts counting, `preci stats` shows the numbers, `preci remove stats` deletes
them. They stay on this computer, in preci's config folder, apart from the runs that are pruned.

Measured: push attempts that a hook held back (and how many different commits), checks run,
checks taken from the cache, and flaky tests seen.

Estimated: hosted minutes not spent, which is the number of blocked commits times the usual length
of your CI jobs. It assumes each blocked commit would have started those jobs once. preci shows no
minutes until it knows a length: with the part `ci` it reads recent successful runs with `gh`,
otherwise add one with `preci stats --job "test=8m"`. It shows money only when you give the price
per minute (`--price`) for the runner and the repo is not public.

```sh
preci stats --since 30d
preci stats --json
```

## Trust

| Level | How a local pass reaches the PR | What it proves |
|---|---|---|
| `signoff` | A `Preci-Verified:` commit trailer and a `preci` commit status posted with your `gh` login | Only that the person who pushed says the checks passed. It is an honor system. |
| `verified` | `preci verify` checks a clean copy of the commit and signs the result. Your [org server](getting-started/org-self-host.md) checks the signature and posts `preci/verified`. | Who claimed which result, for which commit, with which approved checks. Not that the run was honest: the developer controls the computer. |

With signoff on (`preci add signoff`), an agent's green `git push` gets the trailer added to the
last commit, if every required check passed or wasn't needed, the checks ran with exactly the files
of the commit, and the commit is not on a remote yet. Files that are new and not ignored count as
uncommitted. The git hook alone cannot amend, so it only posts the status. The status needs the `gh`
CLI and a GitHub remote. `preci signoff` prints a workflow snippet that skips CI for commits with the
trailer. The trailer has the tree id of the files that were checked. preci takes one that is about
other files off before a push, or stops the push. Anyone can write that trailer.

## Other limits

- A failure that already exists on base still blocks.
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
