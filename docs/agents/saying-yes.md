# Saying yes to new commands

Some things only you may agree to: commands that came with shared checks, an org's policy or a pull, another history of the
shared checks, a `shared` or `org.server` address that only the default branch names, and a finding of the [test guard](../concepts.md#test-guard) that blocks. Until you do, preci runs nothing or
holds the push. An agent can start the question, but never answer it. There is one exception, and only you can
turn it on: [let your agents approve check commands](#let-your-agents-approve-check-commands).

## In Claude Code

Your agent calls two tools of preci's [MCP server](../reference/mcp.md). `preci add claude` connects it. You see two windows:

1. Claude Code asks whether preci may use `preci_approve`. **This window shows the whole text**: which commands wait, where
   they come from, who changed them last, and what your yes covers. New and changed commands come first. Read it here.
2. preci asks once more and names the first commands. "No" is selected. The code in brackets is the same as in the first
   window.

Both need a yes. A long list comes in parts, with both windows for each. If a line above the text says that there is more,
scroll up. The text is made for a window of at least 24 lines and 80 columns.

preci takes only its own text, character for character, so the agent can't add anything to it. What waits is shown as
it is, with two exceptions: of a word that has the whole shape of a known key, such as a GitHub token, you see the start and
the length, and the password in a URL like `https://user:password@host` is hidden. preci doesn't guess from names: the value
after `--token` or `X_PASSWORD=` is shown, because it can be a command. So don't write secrets into a config. Everyone with the
repo can read them there anyway.

A yes in under 2 seconds is asked about once more. After a no, the agent may only ask again when you tell it to, and after
three times preci stops asking in that session.

If you see such a question and didn't expect it, say no. `preci status` shows when and how each approval was given, and the
next run names a new one.

## Everywhere else

Run what the message names, in a terminal that no agent started, and type the code that it shows:

```sh
preci approve policy
```

| Client | How you say yes |
|---|---|
| Claude Code 2.1.246 or newer, in a session with you | in the session |
| `claude -p`, or Claude Code started by another agent | in a terminal |
| Claude Code started with `--settings` or `--disallowedTools` | in a terminal, because preci can't see the hooks |
| Every other client | in a terminal |

Other clients can show such questions too. preci uses that only where somebody has tried it with the real program, and so
far that is Claude Code, on Windows.

## Let your agents approve check commands

An agent that changes a check gets stuck until you type a code. If you don't want to be asked, say so once, in a
terminal of your own, in the repo:

```sh
preci approve agents on              # this repo
preci approve agents on --all-repos  # every repo on this computer
```

preci asks for the code as always. It is off until you do this. The setting is in preci's own folder on your computer,
so no repository, pull or org policy can turn it on, and no agent can: it needs your code. `preci approve agents off`
turns it off again, without a code.

**Know what you give up.** With this on, an agent that can edit `.preci.yml` can also approve what it wrote, once that
is on the default branch. The agent already runs with your rights, so this takes away a stop against mistakes, not a
wall.

An agent then approves in two steps, without a terminal and without a question to you:

```sh
preci approve policy                                   # shows the commands and a code
preci approve policy --code <code> --reason "<why>"    # approves exactly those
```

Over [MCP](../reference/mcp.md) the tool is `preci_approve_commands`. It is listed only where this is on, so a session
that was already open may need a restart to see it. The code is for that one showing and works once. If anything
changed between the two steps, nothing is approved.

You hear of each such approval:

- The agent gets a short summary to tell you: the commands, what they were before, where they come from, why, and how to
  take it back.
- `preci status` lists it, as given by an agent and never as given by you.
- Runs name it until one that you probably read has said it: a run at a terminal that no agent started. The agent is
  told once.
- When preci asks you about commands later, it marks the ones that only an agent approved.

To take one back, or all of them in this repo:

```sh
preci approve undo a_1a2b3c4d
preci approve undo
```

Turning the setting off keeps what was approved before. `undo` takes that back. An approval that was taken back before
you heard of it stays in `preci status` until you have.

An approval of an agent counts in this repo only, also for commands of shared checks. These stay with you even when the
setting is on:

- a finding of the test guard
- an address that preci has not contacted, and another history of the shared checks
- every command where an [org](../getting-started/org-self-host.md) has a say: with a policy, with one that can't be
  had, or with a server that preci has not contacted
- an [eval](../guides/evals.md), which spends money, a command for a [build host](../build-hosts.md) or a name in
  [`pass_env`](../concepts.md#clean-runs), unless an approval of your own already has it. The commands that preci
  found in your checkout when it first ran in the repo count as approved, although it did not ask you
- what you said no to when preci asked you in Claude Code, until you say yes to it. This also undoes what an agent
  approved of it before, or while you were asked. It holds for the same words in the same folder, also with another
  variable or an added `--`. Commands that you approved before are not part of it, and neither are those that
  preci found in your checkout when it first ran in the repo, also when that was after your no. Leaving preci's question
  in a terminal is not such a no. A no counts in the repo where you said it, also with `--all-repos`
- trusting a server on a [build host](../build-hosts.md), and [what runs on GitHub](../reference/cli.md#preci-hosted)

## What this doesn't stop

This stops an agent that uses its tools as they are, not one that sets out to deceive. A program that poses as Claude Code
can answer for you, just as one with a terminal of its own can type the code.

Hooks for `Elicitation` and `ElicitationResult` can answer the second window. If you have some, for whichever server, the
first window names their files, and `preci status` says so later. If one appears while you are asked, nothing is approved.

A hook for `PermissionRequest` can change the text of the first window, even while you read it. If you have one that could
mean preci's tool, the second window names its file. Compare the code in brackets and the commands there with what you read.
A `PreToolUse` hook changes the text before the window opens, so you read what preci gets. `preci status` names both later.

A word that looks like a key can be the name of something that runs. preci shows it whole if a file in the repo or a program on
your `PATH` has that name. It doesn't look for packages in a registry.

Trusting a server on a [build host](../build-hosts.md) stays in a terminal: it lets the host run whatever an org's policy
says from then on, and you compare keys for it.
