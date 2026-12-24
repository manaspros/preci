<!-- fixture: python-pytest -->

# GitHub Copilot CLI (beta)

**Beta: preci has not been tried in a real Copilot CLI session.** It was built from GitHub's
documentation.

Preview first with `--dry-run`, which changes nothing:

<!-- run contains="nothing was changed" -->
```sh
preci add copilot --dry-run
```

Then install it with `preci add copilot`. Remove it with `preci remove copilot`.

## What it adds

In `~/.copilot`, or `$COPILOT_HOME`:

- A hooks file under `hooks/`: a `PreToolUse` hook and a `Stop` hook.
- The [MCP server](../reference/mcp.md) in `mcp-config.json`. If the file already has a server named
  `preci` that runs something else, preci changes nothing and says so.

## What happens

Before a `git push` or `gh pr create`, preci runs your checks. A failing run in `block` mode denies
the command and Copilot gets the digest. When Copilot is about to stop with unchecked changes, the
`Stop` hook tells it to run them.

Copilot has no way to add a note to a command it allows, so warnings reach only the terminal. preci
always exits 0 from the hook, because Copilot denies the command on any other exit code.

preci recognises its entries by their exact content. If you edit one, `preci status` says it is
missing and `preci add copilot` adds a second.

## Heavy builds and tests

The part `memory` works only with Claude Code, and not with the Copilot CLI, so preci can't start its builds and tests safely by itself. Tell it, for example in
`AGENTS.md`, to start them with `preci run -- <command>`. See
[Your own commands](../concepts.md#your-own-commands).

## Next

- [What each agent gets](compare.md)
- [Git hook](git-hook.md): also checks a push that the agent's own hook misses
