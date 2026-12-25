<!-- fixture: python-pytest -->

# What each agent gets

Any coding agent that pushes with git is covered by the git hook. Some have a part of their own that
does more: it stops the agent before the push starts. The table shows the four most used. For Grok Build in the
terminal, Factory Droid, Devin and Qwen Code see [any other agent](any-agent.md).

| What you get | [Git hook](git-hook.md) | [Claude Code](claude-code.md) | [Codex](codex.md) | [Copilot CLI](copilot.md) | [Cursor](cursor.md) |
|---|---|---|---|---|---|
| Turn it on | `preci add git-hook` | `preci add claude` | `preci add codex` | `preci add copilot` | `preci add cursor` |
| Installed for | this repo | all your repos | all your repos | all your repos | all your repos |
| Checks `git push` | yes | yes | yes | yes | yes |
| Checks `gh pr create` | no | yes | yes | yes | yes |
| Agent gets a short report | yes, as the output of `git push` | yes | yes | yes | yes |
| Reminds the agent to check before it stops | no | yes | yes | yes | yes |
| Tells the agent about warnings | yes | yes | yes | no, only the terminal | no |
| Its own builds and tests [share the memory budget](../concepts.md#your-own-commands) | with `preci --` | with `preci add memory` | with `preci --` | with `preci --` | with `preci --` |
| [Search tools](../reference/mcp.md) | with `preci add mcp` | included | included | included | included |
| You [say yes](saying-yes.md) to new commands | in a terminal | in the session | in a terminal | in a terminal | in a terminal |
| Beta, not tried in a real session | | | | yes | yes |

## Which one do I take?

**The git hook and the part for your agent, both.** The checks still run only once per push. The agent's part reacts
earlier. The git hook also sees a push that a script or an alias starts, and your own.

<!-- run contains="the pre-push hook is installed" -->
```sh
preci add git-hook
```

## Any other agent

Add the git hook. A failing push then stops, and the agent reads why in the output of `git push`.
`preci add skill` also tells the agent to run the checks before it pushes. [Any other agent](any-agent.md) has the
details, also for an agent that stops long commands.

If it can use MCP servers, give it the command `preci mcp`. The [tools](../reference/mcp.md) let it search the logs.

## Next

- [Let your agent install it](install.md)
- [When an agent is cut off](../guides/long-runs.md)
