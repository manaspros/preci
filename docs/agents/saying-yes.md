# Saying yes to new commands

Some things only you may agree to: commands that came with shared checks, an org's policy or a pull, another history of the
shared checks, and a finding of the [test guard](../concepts.md#test-guard) that blocks. Until you do, preci runs nothing or
holds the push. An agent can start the question, but never answer it.

## In Claude Code

Your agent calls two tools of preci's [MCP server](../reference/mcp.md). `preci add claude` connects it. You see two windows:

1. Claude Code asks whether preci may use `preci_approve`. **This window shows the whole text**: which commands wait, where
   they come from, who changed them last, and what your yes covers. New and changed commands come first. Read it here.
2. preci asks once more and names the first commands. "No" is selected. The code in brackets is the same as in the first
   window.

Both need a yes. A long list comes in parts, with both windows for each. If a line above the text says that there is more,
scroll up. The text is made for a window of at least 24 lines and 80 columns.

preci takes only its own text, character for character, so the agent can't add anything to it. Values that look like a
password are shown as `[hidden]`, and of a key you see the start and the length. A path, a file of the repo or a program on
your `PATH` is shown whole, even if its name looks like a key. preci can't know the names of packages in a registry.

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

## What this doesn't stop

This stops an agent that uses its tools as they are, not one that sets out to deceive. A program that poses as Claude Code
can answer for you, just as one with a terminal of its own can type the code.

Hooks for `Elicitation` and `ElicitationResult` can answer the second window. If you have some, for whichever server, the
first window names their files, and `preci status` says so later. If one appears while you are asked, nothing is approved.

Hooks for `PreToolUse` and `PermissionRequest` can change the text of the first window, even while you read it. If you have
some that could mean preci's tool, the second window says so, names the file and shows every command whole: only that list
counts. The parts are smaller then, up to two commands each. What doesn't fit goes to a terminal. `preci status` names these
files too.

Trusting a server on a [build host](../build-hosts.md) stays in a terminal: it lets the host run whatever an org's policy
says from then on, and you compare keys for it.
