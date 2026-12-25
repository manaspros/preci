<!-- fixture: python-pytest -->

# Let your agent install preci

Your agent sets preci up, tells you what it changes, and says what only you can do.

First [install the program](../getting-started/install.md). Then paste this into your coding agent, in the repo that should get
preci:

```text
Set up preci in this repo. If the `preci` command is missing, tell me and stop.
1. Run `preci setup --agent`. It prints JSON: what it found, every part, what each part changes,
   and what it recommends and why.
2. Tell me in one line per part what you want to install. Then run the command in `next`, or the
   same command with other `--parts` if I asked for that.
3. If `next` in the answer is `preci init --yes`, run it. It saves the checks as `.preci.yml`.
   Show me the file and ask whether to commit it.
4. Run `preci doctor --agent`. If `ok` is false, run the command in `next` once. If there is a
   `then`, too, ask me before you run `next`, because it changes something that isn't preci's.
5. Tell me everything in `person_must`. Only I can do that. Don't try it yourself.
```

## The commands

No command here asks a question. Each prints one JSON object to stdout, without colours. `format`
goes up when a key changes its meaning.

<!-- run contains="recommended" contains="person_must" -->
```sh
preci setup --agent
```

Without `--yes`, `--parts` only shows what would change:

<!-- run contains="would_install" -->
```sh
preci setup --agent --parts git-hook
```

With it, exactly the named parts are installed:

<!-- run contains="installed" -->
```sh
preci setup --agent --parts git-hook --yes
```

Removing works the same way:

<!-- run contains="removed" -->
```sh
preci remove --agent --parts git-hook --yes
```

| Key | What it holds |
|---|---|
| `ok` | `false` when something did not work. The exit code is 1 then. |
| `error` | The reason, when nothing was done at all |
| `parts` | One entry per part. After an install or a removal: `result` and `reason` |
| `person_must` | What a person still has to do, one sentence each |
| `next` | The one command to run now |
| `then` | After an install or a removal: the command to run after `next`, when `next` only clears the way. Else `null` |

## What only a person can do

- Trust preci's hooks in Codex, with `/hooks`.
- Approve shared commands, or a guard finding. In Claude Code the agent has them asked in the session. Everywhere else they
  type a code in a terminal. See [saying yes](saying-yes.md).
- Decide where CI runs. `preci hosted --agent` shows which jobs GitHub can skip after a pass here, and
  with `--yes` it writes that change on a branch. `preci hosted off` works only for a person.

## Next

- [What each agent gets](compare.md)
- [Start in two minutes](../getting-started/solo.md) shows the same steps for a person
