<!-- fixture: python-pytest -->

# Codex

When Codex pushes or opens a pull request, preci runs your checks first. If one fails, the push stops and Codex gets a few
lines that say what to fix.

Preview first with `--dry-run`, which changes nothing:

<!-- run contains="hooks.json" contains="nothing was changed" -->
```sh
preci add codex --dry-run
```

Then install:

<!-- run contains="/hooks" -->
```sh
preci add codex
preci status
```

**Then open Codex, run `/hooks`, and review and trust preci's hooks.** Codex does not run them
until you do. It asks again whenever a hook changes, for example when the `preci` binary moves.

## What it adds

In `$CODEX_HOME`, or `~/.codex`:

- `hooks.json`: a `PreToolUse` hook for the `Bash` tool and a `Stop` hook.
- `config.toml`: the [MCP server](../reference/mcp.md) under `[mcp_servers.preci]`.

If `config.toml` already has a `[mcp_servers.preci]` that runs something else, `preci add codex`
changes nothing and says how to remove it.

## Remove it

This undoes both:

<!-- run -->
```sh
preci remove codex
```

## What happens

The push and stop behavior is the same as for [Claude Code](claude-code.md), with one difference:
in `async` mode preci only starts the checks and tells Codex the run id. Codex is not woken later.

Codex's own documentation calls hooks a guardrail, not a complete boundary. Add the
[git hook](git-hook.md) if a push must be checked whatever the agent does.

## Heavy builds and tests

A Codex hook can only change a command if it also allows it, which would skip your approval, so preci can't start its builds and tests safely by itself. Tell it, for example in
`AGENTS.md`, to start them with `preci -- <command>`. See
[Your own commands](../concepts.md#your-own-commands).

## Windows

`preci add codex` refuses to install if the path to `preci.exe` has spaces or shell characters
such as `&` or `~`. Install preci in a folder without them. With the install script, set
`PRECI_INSTALL_DIR` first.

Codex runs commands in PowerShell there, or in bash if the model asks for it, and calls both `Bash`.
preci reads a command both ways, so a path such as `cd "C:\work\"` leads to the right repo, and a
push is checked in both shells. If the folder depends on the shell, preci says that it isn't certain.

## Next

- Codex gives a command only 10 seconds unless the model asks for more:
  [When an agent is cut off](../guides/long-runs.md)
- [Git hook](git-hook.md)
