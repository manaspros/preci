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

## Getting more detail

- The last line of the digest says how to get more. Use the `preci_search` MCP tool to search the full logs of the run, or use the terminal: `preci search <text>` finds lines in the logs, and `preci log <run> <check> --lines 1-50` shows part of one check's log.
- `preci status` shows how the last run went. The digest names its run id and checks.
- `preci run --detach` starts a run in the background and prints its id; `preci wait <id>` waits for it and prints the digest.

## When a push is blocked

If the push was blocked with a `preci ✗` message, that message is the digest. Fix the `NEW` failures, then push again. Do not disable the hook, and do not change `mode` or `guard` in `.preci.yml` to get past it.
