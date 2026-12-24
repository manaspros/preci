<!-- fixture: python-pytest -->

# Any other agent

Two parts work with every coding agent, also with one that preci has never heard of:

<!-- run contains="the pre-push hook is installed" -->
```sh
preci add git-hook
```

<!-- run contains="AGENTS.md" -->
```sh
preci add skill
```

The [git hook](git-hook.md) is what enforces. It stops a real `git push`, whoever runs it, and the
agent reads the failures in the output of its own command. The skill only tells the agent to run
the checks before it pushes. The hooks for single agents add two things: they also see
`gh pr create`, and most of them speak up at the end of a turn with unchecked changes.

## What works where

| Agent | `preci add` | Before a push or PR | End of a turn | Reads the skill |
|---|---|---|---|---|
| [Claude Code](claude-code.md) | `claude` | yes | yes | its own copy |
| [Codex](codex.md) | `codex` | yes | yes | yes |
| [Copilot CLI](copilot.md) | `copilot` | beta | beta | yes |
| [Cursor, now Grok Build](cursor.md) | `cursor` | beta | beta | yes |
| Grok Build in the terminal | `grok` | beta | not possible | yes |
| Factory Droid | `droid` | beta | beta | yes |
| Devin, formerly Windsurf | `devin` | beta | beta | yes |
| Qwen Code | `qwen` | beta | beta | yes |
| Gemini CLI, OpenCode, Amp, Goose, Zed | | git hook only | no | yes |
| Kiro and all others | | git hook only | no | if it reads `~/.agents/skills` |

Beta means: built from the agent's own documentation, tested with the payloads it describes, and
not yet tried in a real session. `preci setup --agent` names the agents it finds and never
recommends a beta part by itself.

## The skill

`preci add skill` writes one file, `~/.agents/skills/preci/SKILL.md`. It has the same text as the
one that `preci add claude` puts into `~/.claude/skills`, because some agents read both folders. A
file there that preci did not write is never replaced. `preci remove skill` takes it away.

For an agent that reads no skills, `preci add skill` prints a few lines for the `AGENTS.md` of your
repo. preci does not edit that file.

## Long checks

An agent gives a command a limited time. preci knows Claude Code, Codex, Cursor, Copilot CLI,
Gemini CLI and OpenCode by the variables they set, and any agent that sets `AI_AGENT` or `AGENT`
(the latter not where `CI` is set). For those it ends in time with exit code 3, says which run goes
on in the background, and names the command that waits for it. Some agents on Windows show exit
code 1 for it, because PowerShell passes on nothing else. The text is the same.

An agent that sets nothing looks like a script of yours: neither has a terminal. preci does not
guess then, because a script would take exit code 3 for a failure. Tell it how long the agent
waits, in the environment of the agent:

```sh
export PRECI_AGENT_TIMEOUT=5m
```

## Checks in the background

With `mode: async` in `.preci.yml`, a push goes ahead at once and the checks run in the background.
Claude Code is woken if they fail. No other agent can be woken. So for these, preci names the run
and the command that waits for its result, `preci wait <id>`, and says that nobody will tell the
agent how it ends.

Cursor, Grok Build in the terminal and Devin don't show the agent the text of a hook that lets a
command through. There the agent doesn't hear about the run at all. Use `mode: block` with these, or
look with `preci status` yourself.

## Notes on the beta parts

- **Grok Build in the terminal** gets `~/.grok/hooks/preci.json`, or the same below `$GROK_HOME`. It
  ignores what a hook says at the end of a turn, so there is none.
- **Factory Droid** gets `~/.factory/hooks.json`. An event in that file switches off the same event
  in Droid's `settings.json`. So if you have hooks for the event in `settings.json`, preci adds its
  hook there. If you later add the event to the other file by hand, move all of them into one file.
  A `settings.json` that isn't valid JSON is left alone, and preci says so. With `hooksDisabled`
  in one of these files Droid runs no hooks, and `preci status` tells you.
- **Hooks of other agents.** The Cursor app and Grok Build in the terminal also load the hooks of
  `preci add claude`. Those leave a push to the agent's own part if it is installed and works. If
  not, they check the push themselves.
- **Devin with the hooks of Claude Code.** Devin loads them too, but its shell tool is called `exec`
  and the hook asks for `Bash` or `PowerShell`. Devin's documentation doesn't say that it translates
  the name. So don't count on them before a push: use `preci add devin` or the git hook.
- **Devin** gets `~/.config/devin/config.json`, on Windows `%APPDATA%\devin\config.json`. preci
  speaks up once in each turn. A config file with comments can't be changed by preci: it says so
  and leaves the file alone.
- **Qwen Code** gets `~/.qwen/settings.json`, or the same in `$QWEN_HOME`.
- On Windows, `grok`, `droid` and `devin` need preci in a folder without spaces.
- When the checks only warn, Grok Build and Devin have no way to tell the agent. The text goes to
  stderr.
