<!-- fixture: python-pytest -->

# Codex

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

## In an org repo

With an `org:` block at stage `report` or `enforce`, a push runs `preci verify`: the checks run on a
clean copy of the commit and the signed result goes to your server, which posts `preci/verified`.
If the server can't be reached, the push goes ahead unverified and hosted CI runs. See the
[self-hosting guide](../getting-started/org-self-host.md).

## Windows

`preci add codex` refuses to install if the path to `preci.exe` has spaces or shell characters
such as `&` or `~`. Install preci in a folder without them. With the install script, set
`PRECI_INSTALL_DIR` first.
