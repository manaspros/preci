<!-- fixture: python-pytest -->

# Troubleshooting

Find the message you see, get its cause and the way out. Every heading in `code` is text that preci
prints; `<…>` stands for a name or a number.

**In a hurry?** These three commands answer most questions:

<!-- run exit=1 contains="git version" contains="last run" contains="no runs" -->
```sh
preci doctor    # is preci itself set up right, and what is the fix?
preci status    # what is on here, what runs now, how did the last run go?
preci digest    # the report of the last run again
```

**You must push now?** `git push --no-verify` skips the git hook. Hosted CI then finds what is wrong. The
hooks of Claude Code and Codex have no such switch: push from your own terminal.

## The push was stopped

### `preci ✗ <n> of <m> checks failed`

A required check failed. The last line of the report names the next command. Fix what it shows, commit,
push again.

- `NEW` is yours. `BASE-FAILING` was broken before you. Lint, formatting and type errors of that kind only warn. Tests
  and builds still hold the push. The line `The push goes ahead.` or `The push is held.` says what happens:
  [Old failures](concepts.md#old-failures)
- To let failing pushes through for everyone, set `mode: warn`. See [Modes](concepts.md#modes).

### `blocked by <n> guard flag`

No check failed, but the change makes the checks weaker, such as a skipped or deleted test. This prints
what and why:

```sh
preci explain r_1a2b3c4d
```

Undo the change. If it is right as it is, a **person** has to [say yes](agents/saying-yes.md): in Claude Code
in the session, everywhere else with `preci approve r_1a2b3c4d` in a terminal. See [Test guard](concepts.md#test-guard).

### `the guard could not look at the whole change`

git gave no answer when the [test guard](concepts.md#test-guard) asked what changed. Run `preci run` again. If it
stays, run `preci doctor`. Nobody can approve this one.

### `nothing ran, because a person has not approved these commands on this computer yet`

The commands come from shared checks, an org's policy, or a change to `.preci.yml` or a workflow that somebody merged. Nobody at this
computer has seen them yet. In Claude Code, tell your agent to have you asked. Everywhere else, run this in a terminal:

```sh
preci approve policy
```

It lists the commands. If you trust them, type the code that it shows, then push again.

An agent gets `needs a person's yes`, and the message says how it can have you asked. If you get it yourself, a variable that
coding agents set, such as `AGENT`, is set in your terminal. The message names it. Open a terminal that no
agent started, or unset the variable there.

While newer checks in your own `.preci.yml` wait, the ones approved earlier run instead, and the run says
`newer checks from origin/main wait for a person`. After seven days, and for shared checks or an org's
policy, nothing runs until the approval. [Which checks run](concepts.md#new-commands) has the rules.

### `the checks take longer than your tool may wait`

Nothing is wrong. The agent's shell would have stopped waiting, so the run went on in the background. Run
the command in the message, then push again. The push takes the result and is quick.
[When an agent is cut off](guides/long-runs.md)

### `the code changed during the run`

You committed or edited a file while the checks ran, so the result is about older code. Run `preci run`,
then push.

If a check itself writes a file that is in git, such as a coverage report, the next run accepts it. To stop
this for good, take the file out of git: `git rm --cached <file>`, then add it to `.gitignore`.

### ``the checks ran with what `preci fix` changed``

`preci fix` repaired files that you haven't committed. Run the `git add` and `git commit` that the message
shows, then push again.

### `nothing could be checked, so this was blocked`

The checks have no result, so nobody knows whether the push is right. The rest of the message says why:
mostly a mistake in [`.preci.yml`](#something-is-wrong-in-preciyml) or a folder that
[git doesn't trust](#git-refuses-to-use-this-repo-because-another-user-owns-the-folder).

If git can't read one of its files, another program may have had it open. Push again. If it stays, run the git
command in the message yourself, or `git fsck`.

## The push went ahead, but was not checked

### `not enough memory`

Next to it stands `NOT CHECKED`. The computer had too little memory, also in a second try. This says
nothing about your code, so don't debug it and don't run it in a loop. If the report says that the push
goes ahead, **nobody knows yet whether your code is right**: look at the hosted run of your pull request, or close other
programs and run `preci run`. If the push is held, the report says why. The table is in
[Memory](guides/memory.md#does-the-push-go-ahead).

`not enough disk space` is the same for the disk: make room, then run `preci run`.

### `internal error, not blocking (see preci doctor)`

Before a push, this means that the program that the hook calls is gone, for example after a new Node
version. Put the hook back with `preci add git-hook`.

At the end of an agent's turn it means that preci itself broke. Nothing was pushed. Run `preci doctor`. The
cause is in `preci/hook-errors.log` in the repo's git folder.

### `not checked: over 25 minutes`

The push went ahead, because nothing had failed by then. The named checks were not finished. What passed is saved, so
the next run goes on from there. [Slow checks](guides/slow-tests.md)

If the report says `The push is held: the shared rules require ...`, that check was not finished either. Run
`preci run`, which has no such limit, then push again.

### `this push changes only CI files`

That is on purpose. A change to the checks counts once its pull request is merged, so there is nothing to
check here yet. See [Changes to the checks](concepts.md#changes-to-the-checks).

### `pushing a commit other than HEAD`

The hook checks only the commit that is checked out. Switch to the other branch and run `preci run` there.

### `the folder of this push can't be known before the command runs`

An agent wrote `cd "$DIR" && git push` or similar. Write the folder out: `git -C path/to/repo push`. The
[git hook](agents/git-hook.md) sees such a push in any case.

### `this command pushes from more than one folder`

Only the first push was looked at. Run each `git push` on its own.

### Nothing was printed at all

A green push is silent in the git hook. If you doubt that anything ran:

1. `preci status` lists the checks that preci found. When there are none, every push goes ahead, and the hook says that
   nothing was checked. [Add your checks](guides/checks.md).
2. `preci doctor` says whether a hook is installed here, and whether it can find preci.
3. In **Codex**, open `/hooks` and trust preci's hooks. Codex doesn't run them before that.
4. If you use husky, lefthook or `core.hooksPath`, add the line that `preci add git-hook` prints.

### `nothing needed to run`

No file that you changed matches the `paths` of a check, or its `when` is false. That is not a pass and not
a failure. See [Monorepo](guides/monorepo.md).

## A check doesn't start

### `is not installed, or not on your PATH`

The check needs a program that isn't here. Install it, or install the project's dependencies, such as with
`npm ci`. Then run only that check:

```sh
preci run --only test
```

An agent or a git client can have another `PATH` than your terminal. If the program works in your terminal,
start the agent from there.

### `and the bash that comes with Git for Windows was not found`

The check is written for a Unix shell. preci uses the bash of Git for Windows, never the one of WSL:

```powershell
winget install Git.Git
```

### `the folder it runs in, <folder>, does not exist`

The `cwd` of the check names a folder that isn't there. It counts from the root of the repo.

### `timed out; the log has what it printed`

The check reached its `timeout`. That is no pass, and it stops the push. If it is only slow, raise it in `.preci.yml`:

```yaml
checks:
  e2e:
    run: [npm, run, e2e]
    timeout: 30m
```

If it hangs, look at the end of the log with `preci log <run> <check>`. A test that waits for a key press or
a server is the usual reason.

### `no errors could be read from the log`

The check failed, and preci found no line that looks like an error. Read the log with
`preci log <run> <check>`, or let the tool write a report that preci can read: see
[`report`](reference/config.md#report).

### `waiting for memory, number <n> in line`

Other runs use the memory now. The check starts by itself when it fits, and gives up after 10 minutes.
`preci status` shows who is in front. [How the line works](guides/memory.md#how-a-check-gets-its-turn)

### `git refuses to use this repo, because another user owns the folder`

That is git's own protection. If you trust the folder, run the `git config` command from the message.

## It passes here and fails in hosted CI, or the other way round

- **Something that git doesn't see has changed**, such as `.env`, `node_modules` or the version of a
  program. preci then still reuses the old pass. Run everything once more:

  <!-- run -->
  ```sh
  preci run --fresh
  ```

- **A file is missing from the commit.** preci checks your folder as it is. If it says
  `was part of the check` about a file that is not in the push, commit that file.
- **Another operating system.** A pass here says nothing about the others.
- **The step never ran here.** `preci status` lists the checks that only hosted CI runs.
- **The test is flaky.** See [Flaky tests](guides/flaky-tests.md).

`preci ci` shows why the hosted run failed. See
[Read a hosted failure](guides/github-actions.md#read-a-hosted-failure).

## Something is wrong in `.preci.yml`

A push is held while the file can't be read, because nobody's checks could run. The message names the line
and the column. After the change, `preci doctor` reads the file again.

| The message says | Do this |
|---|---|
| `` has `run` as a single string `` | Write it as a list: `run: [npm, test]`. Or add `shell: true` |
| `is not a duration like` | Write `90s` or `15m` |
| `is not an amount like` | Write `4GB` or `900MB` |
| `` which is not defined under `checks` `` | Correct the name under `depends_on` |
| `depends on itself, so it can never start` | Take the check's own name out of its `depends_on` |
| `but names are compared exactly and` | List each check under `disabled` by its full name. A `*` matches nothing |
| `` gives no `reason` for `` | Say in one line why the check is off |
| `is written twice` | Keep one of the two |

### `checks modified locally`

Your branch or working copy changed `.preci.yml`. `preci run` uses yours. A push is checked with the
one on the default branch until your change is merged. `preci propose` opens the pull request.

### `in .preci.yml without effect`

Shared checks or an org's policy say something else, and they win. `preci status` shows which one. Change it
in the central repo.

### `no base branch found; new/base-failing labels unavailable`

preci can't find your default branch, so it can't say which failures are new. Run `git fetch`. If the repo
has no remote yet, push your main branch.

## Setup and hooks

`preci doctor` prints the command that repairs each finding. `preci doctor --fix` does it for the parts that
went missing, and leaves files that you changed alone.

### `which no longer exists, so nothing is checked`

The hook calls preci at a path where it isn't any more. Run `preci add` with the name of the part again, such
as `preci add git-hook`. To keep this from happening, install preci for your user, not with `npx`.

### `owns the pre-push hook, so preci did not write one`

husky, lefthook or a hook of your own is there already. preci prints the line to add to it. After that,
`preci status` counts the hook as on.

### `is not on your PATH, so typing`

A new terminal won't find `preci`. Run the command that the message shows, then open a new terminal.

### ``already has an MCP server named `preci` that runs``

Another program has taken the name. Run the command in the message that removes it, then `preci add` again.

### `There is no terminal to ask in, so here is the setup as commands`

You started the guided setup in a pipe or from an agent. Copy the commands, or use
[the setup for agents](agents/install.md).

### `found no checks to run here`

There is no script, workflow or test that preci recognises. Write the check yourself:
[Choose your checks](guides/checks.md#start-from-nothing).

## Shared checks

### `did not run:`

The line starts with `the shared checks of <repo>`. This computer has no copy of the central repo and
couldn't get one. Your repo's own checks did run. See whether git can read it, with the address of your
central repo:

```sh
git ls-remote https://github.com/acme/ci-checks
```

### `The history of <repo> is not the one this computer knows`

Someone rewrote the central repo, or another repo has taken its name. preci keeps the old version. Ask the
people who own it. If the new one is right, a person [says yes](agents/saying-yes.md).

## Signoff

### `preci: not marked:`

The push goes ahead and hosted CI runs as always. Reviewers see no commit status `preci`. The rest of the line says why,
and mostly how to change that.

## Jobs that GitHub should skip

### `preci: GitHub runs all jobs of this push`

The push goes ahead, only nothing is saved. The rest of the line says why and what to do.
[When GitHub runs everything](guides/ci-cost.md#when-github-runs-everything)

### `runs, because`

The line names one job that GitHub runs all the same. This shows the plan for every job, with the reasons:

```sh
preci hosted
```

## `preci ci`

| The message says | Do this |
|---|---|
| `` `gh` is not logged in `` | `gh auth login` |
| `is not on GitHub, so there is no hosted result for it` | `git push`, then `preci ci --wait` |
| `so nothing was checked there` | If you just pushed: `preci ci --wait` |
| `GitHub did not start` | GitHub ran nothing, for example because of billing. `preci run` checks here |
| `so preci does not read hosted runs` | `preci add ci` |

## Org server

### `doesn't know which checks count here`

The repo belongs to an org, has no checks of its own, and there is no policy to look in. Nothing was checked.
The rest of the line says why. `preci verify` ends with 1. A push goes ahead when you aren't logged in or the server
doesn't answer, because hosted CI still runs. It is blocked when something on your computer can't be read.

### `, so hosted CI will run the checks`

The checks passed, but the server got no signed result. The rest of the line says why, mostly that you aren't
logged in (`preci login`) or that the server can't be reached. See
[Run your own server](getting-started/org-self-host.md).

## Still stuck?

`preci explain <run>` tells the story of a run in plain words. If preci itself is wrong, open an
[issue](https://github.com/manaspros/preci/issues) with what `preci doctor --json` prints. Read it first:
it has the paths of your folders.
