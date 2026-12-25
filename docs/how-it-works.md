# How it works, and what it touches

You can check here what preci does on your computer before you install it: what it runs, what it writes, and what it
sends. The code is open, and this page is short on purpose.

## One push, step by step

1. You or your agent run `git push`. A hook starts preci before anything is sent.
2. preci asks the remote where your default branch is now, and reads the checks from `.preci.yml` there. If there is no
   such file, it finds them in your scripts and workflows.
3. It leaves out the checks that your change doesn't touch, and takes over those that passed before with the same files.
4. It runs the rest side by side, as far as memory allows, and keeps the full logs.
5. **All passed:** the push goes on. **One failed:** the push stops, and you get a report of a few lines.

Without a push, `preci run` does steps 2 to 4 with your own copy of `.preci.yml`.

## What it runs

- **Your checks**, with your permissions and your environment variables, as if you had typed them.
- **Failed tests a second time**, and a few of them on a clean copy of the base branch, to tell your failures from older
  and flaky ones.
- **`git`**, always. **`gh`**, only for signoff, `preci hosted`, `preci ci`, `preci stats`, `preci propose` and
  `preci policy`, and in a repo with more than one GitHub remote, to find the one it is a fork of.
  **`claude mcp`**, when you add or remove the part for Claude Code or the search tools.

### It is not a sandbox

A check can do whatever you can do. **Don't run preci in a repo whose tests you wouldn't run yourself.** This includes a
stranger's pull request: if you check it out and run `preci run`, its commands run.

### When preci asks first

| The commands come from | preci asks a person |
|---|---|
| checks it found, or a `.preci.yml` that your checkout has (your copy, or where your branch left the default branch) | no |
| `.preci.yml` or a workflow on the default branch, when your checkout doesn't have the command, also the first time | yes, in a repo with a remote |
| [shared checks](concepts.md#shared-checks) or an org's policy | yes, before the first run and for each new command |
| a `shared` or `org.server` address that only the default branch names | yes, before preci contacts it |

Until then the new command doesn't run, and the approved ones [go on without it](concepts.md#new-commands). A person [says
yes](agents/saying-yes.md), in Claude Code or in a terminal. An agent can't.

## What it writes

| Where | What |
|---|---|
| `preci/` in the repo's git folder | Logs, reports (also those that preci asks tools to write) and the search index of the last 50 runs, up to 500 MB. Also saved passes, the history of tests, approvals and the log of hook errors |
| `.preci/out/` in the repo | Only where a check writes its report there: its command names it, or `report.path` in `.preci.yml` does. git doesn't see it: preci adds a line to `.git/info/exclude` |
| `preci/` in your config folder | What preci installed, your switches, copies of files it replaced, approved commands, copies of shared checks, the memory budget and, if you turned it on, the counts of `stats` |
| `preci/` in your cache folder | Clean copies of a commit, for the base branch and `preci verify` |
| Settings of your coding agents, `.git/hooks/pre-push` | Only with `preci add` or the guided setup. `preci remove` takes it out again |
| The program, and a line in your shell profile or your user `Path` | Only the installer. It prints both, and how to undo them |
| `.preci.yml` | With `preci init`, `preci add shared` and `preci remove shared` |

| System | Config folder | Cache folder |
|---|---|---|
| Windows | `%APPDATA%` | `%LOCALAPPDATA%` |
| macOS | `~/Library/Application Support` | `~/Library/Caches` |
| Linux | `$XDG_CONFIG_HOME` or `~/.config` | `$XDG_CACHE_HOME` or `~/.cache` |

**Logs hold whatever your checks print, secrets included, and are not encrypted.**

## What leaves your computer

With what the guided setup ticks for you (the git hook, your coding agent, the search tools and the test guard), preci
**sends none of your code, logs or results** anywhere. It has no telemetry, no update check and no server of its own.

It does one thing on the network: before it runs checks (a push, `preci run`, `preci fix`, your agent's run tool),
it fetches the newest commit of your default branch from your own remote with `git`, at most every five minutes, and
one minute after a failure. That is how everybody runs the same checks.
For that fetch git sends your login for the remote, the name of the branch, and ids of commits that this clone already
has from that remote. It sends no file and no id of a commit that you haven't pushed.
With more than one GitHub remote it also asks GitHub with `gh`, once a day, which of them `origin` is a fork of, and
again while `gh` gives no answer.
Without a connection it takes what it knows. What your checks do on the network is up to them.

These use the network only when you turn them on or use them:

| You use | What happens | Through |
|---|---|---|
| `shared` | fetches the central repo, at most every five minutes | git |
| `signoff` | asks the remote for the commit, then posts a commit status | git, `gh` |
| `preci hosted` | reads your workflows and their runs; before a push asks for the newest main and sets a variable of the repo | `gh` |
| `ci`, and `stats` together with it | reads runs, logs and job times from GitHub | `gh` |
| `preci propose`, `preci policy` | pushes a branch, opens a pull request | git, `gh` |
| `evals` | calls the model with your key | your tool, through a meter on your computer |
| an org server or build hosts | sends signed results and a short report. Never whole logs or source files | HTTPS, git |

What the org server gets and keeps is in [SECURITY.md](../SECURITY.md#what-leaves-your-machine).

## When preci itself breaks

The push is blocked, and the message says why and what to run next. preci never says that all is well when it
doesn't know. You can still push from your own terminal: the message has the command. Only when the `preci`
program itself is gone does the push go ahead.

When the checks take longer than 25 minutes in a hook, the push goes ahead, unless one has failed by then or
the shared rules require one that isn't finished. preci names what was not checked.

## Next

- [Concepts](concepts.md): the rules in detail
- [SECURITY.md](../SECURITY.md): the limits of approvals and signatures, and how to report a problem
