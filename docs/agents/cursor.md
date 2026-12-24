<!-- fixture: python-pytest -->

# Cursor, now Grok Build (beta)

**Beta: preci has not been tried in a real session.** It was built from the documentation of
[Grok Build](https://docs.grok.com/build/agents-window/hooks.md), the new name of the Cursor app. The
app still keeps its files in `~/.cursor`, and the part is still called `cursor`.

This page is about the app. Grok Build in the terminal (`grok`) has other hooks and a part of its
own: `preci add grok`. See [any other agent](any-agent.md).

Preview first with `--dry-run`, which changes nothing:

<!-- run contains="nothing was changed" -->
```sh
preci add cursor --dry-run
```

Then install it with `preci add cursor`. Remove it with `preci remove cursor`.

## What it adds

In `~/.cursor`:

- `hooks.json`: a `beforeShellExecution` hook and a `stop` hook.
- `mcp.json`: the [MCP server](../reference/mcp.md). If the file already has a server named `preci`
  that runs something else, preci changes nothing and says so.

## What happens

Before a `git push` or `gh pr create`, preci runs your checks and answers allow or deny. When the
agent finishes a turn with unchecked changes, the `stop` hook sends it one more message: run them. It
does so once, and not after a turn that you ended.

Cursor has no way to add a note to a command it allows. So with `mode: warn` it is not told about a
failing run, and with `mode: async` it is not told the run id. Use `block`, or look with
`preci status` yourself.

The app also loads Claude Code hooks from `~/.claude/settings.json`. preci's hook there notices that
and leaves the push to the one of `preci add cursor` if that one works, so nothing is checked twice.

On Windows, `preci add cursor` refuses an install path that would need quoting, such as one with
spaces.

## Heavy builds and tests

The part `memory` works only with Claude Code, and not with Cursor, so preci can't start its builds and tests safely by itself. Tell it, for example in
`AGENTS.md`, to start them with `preci -- <command>`. See
[Your own commands](../concepts.md#your-own-commands).

## Next

- [What each agent gets](compare.md)
- [Git hook](git-hook.md): also checks a push that the agent's own hook misses
