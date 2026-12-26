<!-- fixture: python-pytest -->

# When an agent is cut off

The shell tool of a coding agent stops waiting after a while. If preci knows how long your agent waits, the checks go on
in the background and you take up the result again. If it doesn't, the checks stop with the agent, and you
tell preci once how long the agent waits.

## Do this

If the output names a run id, wait for that run:

```sh
preci wait r_1a2b3c4d
```

Without an id it takes the latest run of this repo, so you don't have to start a new one:

<!-- run exit=1 contains="preci" -->
```sh
preci wait
```

It prints the same report as `preci run`. If it says that the run is still going, run `preci wait` again. If it says that
the run was stopped, or that there is none, start over with `preci run`.

If a **push** was held for this reason, wait for the run and push the same commit again. The push takes
the result and doesn't run the checks twice.

## What happens

Shortly before the agent's time is up, `preci run` and the git hook hand the run over. It goes on in the
background. preci prints its id and the command that waits for it, and exits with 3.

| Agent | How preci knows it | preci hands over after |
|---|---|---|
| Claude Code | `CLAUDECODE` is set | `BASH_DEFAULT_TIMEOUT_MS`, or 2 minutes, less 15 seconds |
| Codex | `CODEX_THREAD_ID` or `CODEX_SANDBOX` is set | 8 seconds, because a command gets 10 seconds unless the model asks for more |
| Cursor, Copilot CLI, Gemini CLI, OpenCode | they set a variable of their own, such as `CURSOR_AGENT` or `GEMINI_CLI` | 105 seconds |
| an agent that sets `AI_AGENT` or `AGENT` | `AGENT` doesn't count where `CI` is set | 105 seconds |
| any other | it can't, unless you [set the time](#change-the-time) | never. If the agent stops the command, the checks stop too |

When Claude Code or Codex itself pushes, its hook runs the checks before the push starts. That has its own limit of 25
minutes, so nothing is cut off there.

A run that is silent for 30 seconds says that it is still going. For a person at a terminal the run just goes
on in front of them.

## Change the time

Say how long your agent waits, in the terminal that you start the agent from. This works for any agent, also
for one that preci doesn't know:

```sh
export PRECI_AGENT_TIMEOUT=2m
```

```powershell
$env:PRECI_AGENT_TIMEOUT = "2m"
```

- **Take the limit of your agent, not the time that your checks need.**
- preci hands over 15 seconds before the limit, or after 80% of it if that is later. With `10s` that is after 8 seconds.
- It holds for this terminal. To keep it, put the line in your shell profile.
- Your own `preci run` in that terminal hands over at the same time, too.

To see that it works, let the agent run `preci run --fresh` on checks that take longer. It gets a run id instead of being
stopped.

## Start a long run in the background yourself

<!-- run contains="r_" -->
```sh
preci run --detach
```

This prints the id at once. `preci status` shows how far it is.

## Next

- Make the run fit: [Slow checks](slow-tests.md)
- The report says `NOT CHECKED`: [Memory](memory.md)
