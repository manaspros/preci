<!-- fixture: python-pytest -->

# Cursor (beta)

**Beta: preci has not been tried in a real Cursor session.** The address of Cursor's hook
documentation redirects to a page under another name, so preci could not confirm that it describes
the Cursor app.

Preview first with `--dry-run`, which changes nothing:

<!-- run contains="nothing was changed" -->
```sh
preci add cursor --dry-run
```

Then install it with `preci add cursor`. Remove it with `preci remove cursor`.

## What it adds

In `~/.cursor`:

- `hooks.json`: a `beforeShellExecution` hook.
- `mcp.json`: the [MCP server](../reference/mcp.md). If the file already has a server named `preci`
  that runs something else, preci changes nothing and says so.

## What happens

Before a `git push` or `gh pr create`, preci runs your checks and answers allow or deny. There is
no hook at the end of a turn, so Cursor is not reminded about unchecked changes.

Cursor has no way to add a note to a command it allows. So with `mode: warn` it is not told about a
failing run, and with `mode: async` it is not told the run id. Use `block`, or look with
`preci status` yourself.

Cursor can also load Claude Code hooks from `.claude/settings.json`. When both run, a passing run is
reused, but a failing push runs the checks twice and both deny it.

On Windows, `preci add cursor` refuses an install path that would need quoting, such as one with
spaces.

## Heavy builds and tests

The part `memory` works only with Claude Code, and not with Cursor, so preci can't start its builds and tests safely by itself. Tell it, for example in
`AGENTS.md`, to start them with `preci run -- <command>`. See
[Your own commands](../concepts.md#your-own-commands).

## Next

- [What each agent gets](compare.md)
- [Git hook](git-hook.md): also checks a push that the agent's own hook misses
