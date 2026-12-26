# Concepts

The ideas behind preci, each in a few lines: what a check is, what your change is compared with, what the labels and
modes mean, and what a pass is worth. For a task, take a [guide](README.md#guides).

## Checks

A check is a command. preci runs the checks that have no dependency on each other in parallel, and
runs all of them even after one fails.

If there is a `.preci.yml`, it alone says what runs. See the [reference](reference/config.md).
Without one, preci looks in this order:

1. A CI entry point: `bin/ci`, `make ci`, `npm run ci`, `just ci` or `mise run ci`. preci takes it only
   if all that it runs can run on your computer.
2. The `run:` steps of `.github/workflows/` that are checks, also those in reusable workflows and
   composite actions of the same repo (`uses: ./...`). See [below](#steps-of-a-workflow). Actions of
   others are not emulated.
3. For each of lint, types and unit tests that is still missing: the scripts of the repo (package.json,
   Makefile, justfile, Taskfile, mise, composer) and then the usual command of the language, such as
   `cargo test`, `go test ./...`, `pytest` or `./gradlew test`.

Wherever a command comes from, there are three answers.

**What runs without asking.** Direct calls of known check tools with options that are on preci's list for that tool,
such as `eslint .`, `tsc --noEmit`, `cargo test` or `ruff check`. Scripts of a `package.json` whose text is such a
call, or several joined with `&&`; the same holds for their `pre` and `post` scripts and for scripts that they start.
Plain installs from the lock file, such as `npm ci`, when no `package.json` in the repo runs a script on install.
Ordinary variables may stand in front (`CI=1 jest`, `cross-env NODE_ENV=test jest`), and so may `c8` or `nyc`. Nothing
else of the shell, no option that preci doesn't know, and no tool in a mode that writes files, such as `prettier
--write`. A linter whose settings turn on `fix`, or take more settings from another file, isn't in this group either.
Neither is a reporter that the tool doesn't bring itself, nor a report that goes anywhere but `coverage`, `reports`,
`test-results`, `target`, `dist` or `.preci`. A report without a folder, such as `coverage.out` or `junit.xml`, is
fine if git doesn't track that file and it is new or the report of an earlier run.

**What preci asks about.** Everything else that looks like a check: a Makefile, just, Task, turbo, nx, tox, gradle,
pre-commit, `bin/ci`, scripts in any language, and tests that need a browser or the running app. Also all tests of a
repo that has a driver for a database server or a cloud database among its dependencies or in its lock file, such as
`pg`, `psycopg` or `firebase-admin`: they could empty a database that you use. See [below](#checks-that-you-pick).

**What it never runs and doesn't offer.** What visibly publishes, deploys, deletes or resets data, writes outside of
the repo, installs software, uses real settings or writes over your `.env`. `preci init` names it under "These
stay out". This search is a help for you and can miss something. What protects you is the first rule:
nothing else runs before you say yes.

### Checks that you pick

`preci init` shows these checks with the text that it could read: the scripts, recipes and files that a command names.
A command can start more than that, for example a program that starts another one. preci can't tell, so it never says
that you have seen all of it. Look into the files before you pick one.

None of them runs, is saved or is ticked by itself. preci prints a command for each:
`preci init --yes --pick <name>@<number>`. The number stands for the text that was shown, and for nothing more.

`preci setup --agent` lists the same for an agent under `can_pick`, and the steps that were not taken under
`not_taken`. The agent can propose checks. You decide.

A pick is for the text that was shown. Without the number, or if the text is another one by then, preci picks nothing
and shows it again. Later changes don't ask again, because the tests of a branch are code of that branch anyway.

A command that visibly does harm can't be picked: `--pick` says which part it is. If you want it all the same, write
it into `.preci.yml` by hand. A pick changes where a check runs. What you wrote into its entry, such as
`paths` or `timeout`, stays.

If nothing can run here, preci says that pushes are not checked: in the setup, in `preci init`, in
`preci doctor` and at each push.

### Steps of a workflow

Workflow steps are written for a machine that is thrown away. The rule above
holds for each step. A step that doesn't run here gets `where: remote`: only hosted CI runs it.
[Which steps run here, and why](guides/github-actions.md#why-a-step-stays-on-github)

A workflow that only starts for some files (`on.push.paths`) gives that list to its checks here, as
their `when`. This happens only if GitHub skips the workflow in the same cases: every trigger for a push
or a pull request must have the same plain list. With `paths-ignore`, with a `!` or another special
sign, or with different lists, the checks always run. `*` also matches a `/` here, so a check can run
more often than on GitHub. The list only says whether a check runs. A saved pass still depends on all
files, because a test can read others than those in the list.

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
person [agrees](agents/saying-yes.md).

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
  `preci approve policy`. A person [says yes](agents/saying-yes.md), in Claude Code or in a terminal. An agent can't,
  unless a person [lets agents approve check commands](agents/saying-yes.md#let-your-agents-approve-check-commands).
  What an agent approved doesn't become this set.
- Such a run never counts as verified. The commit isn't marked as checked, so hosted CI runs.

Nothing runs and the push is held when there is no such set: nothing was approved yet, the file of
approvals can't be read, the commit of the set isn't part of the default branch, or two sets lie on
different lines of its history. The same after seven days of waiting, and when shared checks or an
org's policy wait, and also when the set has no checks, lacks its shared checks, or an address waits
for a person. A set approved with an older preci says nothing about its commit, so approve once.

Whenever nothing waits, the newest `.preci.yml` becomes that set. After the default branch was
rewritten, one approval on its newest commit is enough.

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

For each new failure, and each without a label, it has the file and line, the message, the expected and
the received value, and the first line in your own code, as far as the tool says them. Of a
`BASE-FAILING` or `FLAKY` one it has only the name. When there is no room for every failure, it says how many are missing and
the command that shows them. `preci log` has each message and diff in full, also when the tool wrote
them to a report instead of printing them.

If the tool said it shorter itself, the digest quotes the tool. For a tool that preci doesn't know, it
shows the end of the output.

- `NEW`: caused by your change, as far as preci knows. The check or the test passed on base, or
  there is no base to compare with.
- No label: preci has not seen how the test does on base, or that run didn't say so by the test's
  name. The failure may be older than your change.
- `BASE-FAILING`: the same failure was seen on the base branch. The label alone doesn't let a push
  through: the line `The push goes ahead.` or `The push is held.` says what happens. See
  [Old failures](#old-failures).
- `FLAKY`: the test has both passed and failed on the same inputs. preci reruns failed tests to
  find this out. It runs only those tests again when the check, or its package.json script, is one
  command of a tool that can pick them: vitest, jest, mocha, `node --test`, pytest, unittest,
  `go test` or `cargo test`. Otherwise the whole check runs again, also when the tool didn't find one
  of the tests, with `shell: true`, or when a name or path has characters that a shell could take for
  a command. With vitest, jest, mocha and `node --test`, one such name is still picked by its
  words. A check that passes on the second try says so, and nothing of it is `NEW`. A test that
  has failed in three runs on the same files, and never passed, is not tried again.
  [What that means for the push](guides/flaky-tests.md)

`could not start` means a program the check needs is not installed, or its folder does not exist.
It says nothing about your code. The check still counts as not passed, so in `mode: block` the push
is stopped. The digest names the program and the command to run once it is installed.
If the log has other errors too, the check did run: they are shown as failures, next to the missing
program.

A label is only as good as the history preci has. It runs up to five failing tests on a clean copy of the base
branch to learn about them.

## Old failures

Lint, formatting and type errors that were already there on the base branch only warn. The push goes
ahead if nothing else fails. The warning names the check, and the commands to look at it and to repair
it. Agents are told to leave it alone unless someone asks. This holds in every agent's hook and in the
git hook.

A failed test or build always holds the push, also when it fails on the base too. `BASE-FAILING` then
tells you that it is not from your change, and nothing more.

An old failure is still no pass. The check stays failed, `preci run` exits with 1, and the commit isn't
marked as checked, so hosted CI runs.

preci has to prove that all the check found is old. It runs the check on the base commit, in a temporary
worktree, and compares finding by finding: the file, the rule, the whole message, the line and the column. One finding
that is not proven to be on the base holds the push.

- The file has to be a file that the base commit has under exactly the name that the tool gave, not a
  link and not reached through one. Upper and lower case count.
- A file that your change doesn't touch: the finding is old if the base has it on the same line, in the
  same column.
- A file that your change touches: the finding's line has to be in a part that didn't change. That part
  needs a line above the finding and a line below it that the file had exactly once before and has exactly
  once now. For a finding on the first or the last line, that end of the file stands for the missing one.
  Without them a copy of old code could not be told from the old code.
- A line that your change added or edited is new, even if you repaired a finding with the same text
  elsewhere in the file.
- A file that you renamed and didn't edit keeps its findings. After a rename with edits they count as new.

So an old finding can hold the push although you didn't write it, when everything around it is repeated
elsewhere or was changed. One limit remains: if you repair code in one place and write the same lines
again in another, and after that they are the only such lines, preci takes them for the old ones, moved.

Formatting has a limit. Prettier and `ruff format` only say that a file is not formatted. So a file that
was already unformatted keeps warning, also when your change makes its formatting worse.

The comparison works for a check that runs one of these tools and nothing else:

| Tool | Command | It also needs |
| --- | --- | --- |
| ESLint | `eslint` | rules that look at one file only |
| Prettier | `prettier --check` | |
| TypeScript | `tsc --noEmit` | no `declaration`, no `--build` |
| Ruff | `ruff check`, `ruff format --check` | |

For ESLint, Prettier and TypeScript, the program has to be in the `node_modules` of the repo's main
folder. An npm script such as `npm run lint` is fine if it has no `prelint` or `postlint`.

With any doubt the push is held, and the report says why:

- The check runs another tool, a script with several commands, or a flag that preci doesn't know.
- The check has `shell: true` and is a tool that writes a report only when asked, such as `ruff check`:
  preci asks for none in a shell, so what it finds is never old.
- A message names a line number, such as ruff's F811 or `no-shadow`. A line added above it changes the
  text, so the finding counts as new.
- Warnings count toward the result (`--max-warnings`).
- The tool stopped early, for example at a syntax error, or printed a line that preci doesn't know.
- A finding depends on other files that may be missing on the base, such as `import/no-unresolved`, a rule
  with type information, or a module that TypeScript can't find.
- The change edits the settings of the tool, or a file such as `package.json` or a lockfile. The base uses
  the packages that are installed now.
- An installed package is really a folder of this repo, as in a workspace. The base would read the code of
  your change.
- The check needs another check that makes files for it, or it ran on a build host.
- No remote has the base commit. It goes out with this push then, and so does what it broke.
- A finding names no line of its file, such as one in a notebook, and the change touches that file.
- A touched file ends lines with something else than LF or CRLF. Some tools count those as lines and git
  doesn't.
- Two checks that can run at the same time write one report file, because `report.path` in `.preci.yml` is the
  same for both. Give each its own. Reports that preci asks for by itself are always apart.
- It doesn't finish on the base. All checks together get five minutes there. In a push, preci asks the base
  while the slower checks still run. That answer counts only when the run sees at its end that no file changed.

A passing run never waits for this, nor does one that fails for something known to be new. A proven
answer for a base commit is kept for an hour. `preci run --fresh` asks again.

When lint, formatting or types fail, the checks that need them (`depends_on`) still run. After any other
failure they are skipped, and then the push is held.

A check that an org's or a central repo's rules require counts as before: it holds the push, even if
the base fails too.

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

A hook holds a push for at most 25 minutes. Then it stops the checks that still run. What was done
by then counts: a check that failed stops the push, unless the failure is [old](#old-failures). So does one
that isn't finished, if an org's or a central repo's rules require it. Otherwise the push goes ahead, and preci says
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
to 500 MB, and those of the base branch that the [test guard](#test-guard) compares with.

## Test guard

The guard looks for changes that make checks pass by weakening them:

- fewer tests run than on base
- new skip, only, xfail or ignore markers
- deleted test files or tests
- fewer assertions in changed tests
- edits to `.preci.yml`, CI workflows and test or lint config
- new lint or type suppressions

The number of tests on base is the highest of your saved runs of that commit, for each check. A run with edited files doesn't
count as one of the base, and one with new files only when no other run passed. The message names the run and its number.
If that number is too high, for example because a database was there that day, make a new commit on the base branch, run
`preci run` there and merge it into yours. An approval lasts only until the next change. Checks that have
no number on base are named and not compared. If a check depends on
something outside the repo, such as a database, a cached pass can have too few tests. `preci run --fresh` counts them again.

It works from text patterns, so it can miss things and can flag honest changes. It also reads files
that git was told to skip (`git update-index --skip-worktree`), but not what a `clean` filter keeps
out of the commit. `preci explain
<rule>` explains a rule. It is on by default. `preci remove guard` turns it off.

A submodule has no lines of its own. The guard still sees the old lines of a file that became a submodule or a link.

If git gives no answer when the guard asks what changed, the guard doesn't take that for "no changes". It reports
`could-not-look`, which nobody can approve. With `guard: block` the push is held. With `guard: warn` it goes ahead, and
the run counts neither for signoff nor for `preci verify`. Run `preci run` again, and `preci doctor` if it stays.

## Approving a guard finding

An approval is only needed when the guard blocks. In Claude Code a person says yes in the session. Everywhere else they run
`preci approve <run>` in a terminal and type back a code. The approval covers only that exact state of the repo.

[Saying yes](agents/saying-yes.md) shows both ways, and what they don't stop.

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

## Clean runs

A normal run uses your working copy, so a check can pass because of something that only your computer has: a file that
git ignores, or a variable that your shell sets. `preci run --clean` finds that before GitHub does. It checks a clean
copy of your last commit and needs no server. The result looks like the one of `preci run`.

- **Files:** those of the commit and nothing else. Your uncommitted changes are left out, and preci names them. The
  checks themselves still come from the `.preci.yml` in front of you.
- **Packages:** what `setup` in `.preci.yml` installs, such as `setup: [npm ci]`. preci keeps the copy, so `setup` runs
  again only after a new commit, or after a run in which a check failed: that check may have changed the packages. A package
  folder that only a check made is gone in the next run.
- **Variables:** a fixed list, such as `PATH`, `HOME`, proxies and where caches are. `CI` is `true`. What a check has under `env:`
  counts as always. When a check fails and mentions a variable of your shell that it didn't get, preci names it, without its value.
- **Your working copy stays out:** folders in it, such as `node_modules/.bin` or an active `.venv`, are taken out of the `PATH`,
  and variables that lead into it are not passed. The same goes for other worktrees of the repo.
- **Settings:** npm, pip and git don't read the ones in your home folder. Only `setup` uses your git settings, and `.npmrc` or
  `pip.conf` if they have a login or an address in them, or if you chose the file with `NPM_CONFIG_USERCONFIG` or `PIP_CONFIG_FILE`.
  Other tools still read yours. preci names the ones it knows of: Cargo's `config.toml`, and in a folder above the copy a
  `node_modules` or settings of Prettier, ESLint, Ruff, rustfmt or Clippy. It doesn't name those of yarn, pnpm, uv, Bundler,
  Gradle and Maven.
- **Versions:** when a workflow or a version file such as `.nvmrc` asks for another version than the one here, one line says so.

If `setup` or a check needs a variable of your shell, such as the token for a private registry, write its name into
`.preci.yml`. The value stays on your computer, and a [build host](build-hosts.md) doesn't get it:

```yaml
pass_env: [NPM_TOKEN]
```

A name counts once it is on the default branch, and a person approves each new one like a command. That also goes for the
first `.preci.yml` of a repo: until it is on the default branch, no name counts.

A pass counts for the next commit while the files of the check and what `setup` works with stay the same: its commands, the
manifests and lock files, files that the commands name, and the versions of the tools. When `setup` reads another file, name it in
`setup_inputs` of the [org policy](reference/policy-files.md), or run `preci run --clean --fresh`. New packages also run a check whose
`paths` didn't change.

Test counts and older failures are compared with other clean runs only. Without one of the base, the
[test guard](#test-guard) can't see that tests are gone. `preci run --clean` and `preci explain` then say so, and a push does
with `guard: block`. The push goes ahead. `preci run --clean` on the base makes the count.

Build caches that mark themselves as one stay for the next clean run, such as Cargo's `target`. `preci run --clean --fresh` starts
from nothing, and `preci clean` removes the copies.

To check every push and pull request this way, write `clean: true` into `.preci.yml`. It counts once it is on the default branch.

**It is not another computer.** The operating system, the tools and the packages installed for all of it are yours.
A program that is installed as a link into your working copy, as `npm link` does, still runs from there.
If the repo is your home folder itself, a clean run doesn't find the tools below it, such as those in `~/.cargo/bin`.
A failure that only Linux or macOS has is still found there, so those jobs stay on GitHub. Evals keep all your
variables, because the key for the model is one of them.

## Trust

| Level | How a local pass reaches the PR | What it proves |
|---|---|---|
| `signoff` | A `preci` commit status posted with your `gh` login | Only that the person who pushed says the checks passed. It is an honor system. |
| `verified` | `preci verify` checks a clean copy of the commit and signs the result. Your [org server](getting-started/org-self-host.md) checks the signature and posts `preci/verified`. | Who claimed which result, for which commit, with which approved checks. Not that the run was honest: the developer controls the computer. |

How to use them is in [Stop paying twice](guides/ci-cost.md#stop-paying-twice).

With signoff on (`preci add signoff`), a push gets the status if every required check passed or wasn't
needed, and the checks ran with exactly the files of the commit. Files that are new and not ignored
count as uncommitted. It needs the `gh` CLI and a GitHub remote.

`preci hosted` is on the same level. It lets GitHub skip the jobs whose checks passed here, for one
commit at a time. The mark is a repo variable `PRECI_PASSED_<commit>`, which each job looks up in its
`if:`. Everyone who can write to the repo can set it. preci deletes marks after 3 days and keeps at
most 300. A mark that is gone means that GitHub runs the job.

One case is not covered: you run a skipped job again by hand on GitHub and it fails, and then a new
event starts the workflow for the same commit, such as a pull request that is opened later. GitHub
then skips the job again. Push a fix, and the new commit is checked as always.

## Other limits

- The git hook does not check a push of a commit other than `HEAD`.
- An agent's `cd <path> && git push` and `git -C <path> push` are checked in that folder. With a
  variable in the path, or a `cd` that may not happen (in an `if`, after `||`), preci checks the
  current folder and says that the other was not checked.
- The agent hook reads the command, not what it starts. It misses a push in a script, in a `trap`,
  behind a git alias or a variable (`$GIT push`), and `git send-pack` and `git subtree push`. The git
  hook (`preci add git-hook`) sees all of these.
- The git hook checks your working tree as it is, including uncommitted changes, unless `.preci.yml` says
  [`clean: true`](#clean-runs).
- `git push --no-verify` skips the git hook.
- An error is no pass: if git can't answer, or preci itself breaks, the push is blocked. With `mode: warn`
  or `async` it goes ahead and says that nothing was checked.
- A push waits at most 25 minutes for its checks. See [Long runs](#long-runs).
- Checks run directly on your machine, not in a sandbox.
- A local pass says nothing about other operating systems, also not with [`--clean`](#clean-runs).

## Next

- [How it works, and what it touches](how-it-works.md)
- [Choose your checks](guides/checks.md)
- [Troubleshooting](troubleshooting.md)
