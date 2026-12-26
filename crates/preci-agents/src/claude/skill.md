---
name: preci
description: Run the repo's CI checks locally before pushing or opening a pull request, and read the failures. Use before any `git push` or `gh pr create`, and when a push was blocked by preci.
---

# preci: local CI before you push

preci runs this repo's checks on your machine and tells you what would fail in CI.

## Before you push

1. Run `preci run --agent`. It prints a short digest (at most about 400 tokens). When it says that the run goes on in the background (exit code 3, or 1 in some PowerShell tools), use the `preci wait` command it prints, and don't start the checks again.
2. Fix every line marked `NEW`. Those failures are caused by your change.
3. Lines marked `BASE-FAILING` already fail on the base branch. That is only information. The digest says what happens: `The push goes ahead.` or `The push is held.` Old lint, formatting and type errors let it go ahead, old tests and builds don't. Tell the user, and fix them only if asked.
4. Lines marked `FLAKY` pass and fail without code changes. Re-run once; do not chase them.
5. `could not start` means a program the check needs is missing, not that the code is wrong. Install what it names, or ask the user to.
6. Run `preci run --agent` again until it reports no failures, then push.

A `guard:` line means preci caught something that looks like weakening the checks (deleted tests, edited CI config, skipped tests). Undo that change instead of working around it. By default it is only a warning; when the digest says `blocked by`, the push waits until the change is undone or a person approves it.

## Heavy builds and tests

Start a build or a test run of your own with `preci -- <command>`, such as `preci -- npm test`. The output and the exit code stay the same. It waits until the command fits into the memory that is left, and stops it before the computer runs out.

Never use it for a command that a permission rule denies, that was refused, or that needs a question to the user first. Start such a command without preci, so that the rules decide. If preci says that nothing was started and ends with exit code 2, do the same: run the command that it names, with everything that stood in front of `preci --`, and nothing else changed.

Exit code 3 with `not enough memory` means that there is no result: neither a pass nor a bug. Do not change code for it. Free some memory (stop servers and other builds that you started), then run the command that the last line names. If it happens again, run a smaller part or tell the user.

Start servers and watchers (`npm run dev`) without preci: they never end, so they would hold memory that your tests need. A command in the background ends with the shell that started it; put `nohup` in front if it has to go on.

## When a person has to say yes

New commands of shared checks, of an org or from a pull, and a guard finding that blocks, need the user's yes. You can't give it, and don't send the user to a terminal for it: call the MCP tool `preci_waiting` (with `what` set to the run id for a guard finding), then `preci_approve` with the text that it returned, unchanged. The user is asked right here. After a no, leave it, unless the user tells you to ask again.

If the user is asked in your session about something they didn't expect, tell them what it is for. If those tools are missing, or preci says that it can't ask here, give the user the one line that it names.

## Only where the user let you approve

A user can let agents approve check commands (`preci approve agents on`, theirs to run, never yours). Then the refusal says so, and you call `preci_approve_commands`, or run `preci approve policy`. It shows the commands and a code. Read the commands. If they are what the work needs, call it again with that code and a one-line reason (`preci approve policy --code <code> --reason "<why>"`). Then tell the user the summary it returns, in your answer. Don't approve a command that you don't understand or that does more than run checks: tell the user instead.

Guard findings and everything it lists as left to a person stay with the user.

## Getting more detail

- The last line of the digest says how to get more. Use the `preci_search` MCP tool to search the full logs of the run, or use the terminal: `preci search <text>` finds lines in the logs, and `preci log <run> <check> --lines 1-50` shows part of one check's log.
- `preci status` shows how the last run went. The digest names its run id and checks.
- `preci run --detach` starts a run in the background and prints its id; `preci wait <id>` waits for it and prints the digest.

## When a push is blocked

If the push was blocked with a `preci ✗` message, that message is the digest. Fix the `NEW` failures, then push again. Do not disable the hook, and do not change `mode` or `guard` in `.preci.yml` to get past it.
