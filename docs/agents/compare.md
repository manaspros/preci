<!-- fixture: python-pytest -->

# What each agent gets

Any coding agent that pushes with git is covered by the git hook. For four of them there is a part of its own that
does more: it stops the agent before the push starts. The table shows what else each one gets.

| What you get | [Git hook](git-hook.md) | [Claude Code](claude-code.md) | [Codex](codex.md) | [Copilot CLI](copilot.md) | [Cursor](cursor.md) |
|---|---|---|---|---|---|
| Turn it on | `preci add git-hook` | `preci add claude` | `preci add codex` | `preci add copilot` | `preci add cursor` |
| Installed for | this repo | all your repos | all your repos | all your repos | all your repos |
| Checks `git push` | yes | yes | yes | yes | yes |
| Checks `gh pr create` | no | yes | yes | yes | yes |
| Agent gets a short report | yes, as the output of `git push` | yes | yes | yes | yes |
| Reminds the agent to check before it stops | no | yes | yes | yes | no |
| Tells the agent about warnings | yes | yes | yes | no, only the terminal | no |
| [Search tools](../reference/mcp.md) | with `preci add mcp` | included | included | included | included |
| Beta, not tried in a real session | | | | yes | yes |

## Which one do I take?

**The git hook and the part for your agent, both.** The checks still run only once per push. The agent's part reacts
earlier. The git hook also sees a push that a script or an alias starts, and your own.

<!-- run contains="the pre-push hook is installed" -->
```sh
preci add git-hook
```

## Any other agent

1. Add the git hook. A failing push then stops, and the agent reads why in the output of `git push`.
2. Tell the agent what to do. Put this in the file with instructions that it reads, such as `AGENTS.md`:

   ```text
   Before you push, run `preci run --agent` and fix what it reports. If it says that the run goes on in the
   background, run the `preci wait` command that it prints.
   ```

3. If the agent stops long commands, tell preci when:
   [Change the time](../guides/long-runs.md#change-the-time).

If it can use MCP servers, give it the command `preci mcp`. The [tools](../reference/mcp.md) let it search the logs.

## Next

- [Let your agent install it](install.md)
- [When an agent is cut off](../guides/long-runs.md)
